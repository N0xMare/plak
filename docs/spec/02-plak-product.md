# The Plak product

Plak ships one actor host, two standalone executables and a command-line
client. The host is the
hosted actor host of section 4.8: the `Home`, `Tree` and `Line` Durable
Objects and a `RunnerLink` relay, built to wasm32 over `plakd-core` and
deployed from `deploy/cloudflare/host/`. It runs on Cloudflare Workers or,
self-hosted, under the pinned `workerd` (section 4.6). `plak-gateway` is the
credential gateway (section 4.7) and `plak-runner` is the runner machine
(section 2.1). External clients speak wire protocol 14 to the host (section
4.4); the `plak` command line is one of them (section 5). This chapter governs what
the product stores, accepts, presents to models and operators, and refuses.

Chapter 00 owns layering and persisted versions, chapter 01 the library,
chapter 03 the agent tree, chapter 04 security, and chapter 07 the
configuration files. The hosted settings document is described here only
where behavior depends on it; its grammar is
`crates/hosting/plakd-wire-types/src/hosted_settings.rs`. The
[spec README](README.md) defines normative keywords. The
[hosted host README](../../deploy/cloudflare/host/README.md) is the
deployment guide.

## 1. Product shape

The product is three deliverables:

- **The host.** One Worker bundle built by `deploy/cloudflare/host/build.sh`
  from the `plakd-cloudflare` crate and the Worker's JavaScript modules. It
  is deployed with `deploy.py` or served locally by `local/run.sh`. It has
  no installer, no native binary and no second runtime.
- **`plak-gateway`**, over `crates/hosting/plakd-gateway`: the machine's
  provider logins and API keys, served to callers over the gateway protocol.
  It runs no model, runner or agent tree.
- **`plak-runner`**, over `crates/hosting/plakd-runner`: the runner daemon,
  its `connect --stdio` bridge and its outbound edge uplink. It holds no provider
  credential and runs no model.

`install.sh` installs only `plak-gateway` and `plak-runner` from a GitHub
Release, into a versioned directory with links in the user's binary
directory. It refuses a release that ships `plakd` and names that release's
own installer instead.

There is no terminal UI, web UI or clipboard capture; the `plak` command
line is the one bundled client (section 5).
Clients own appearance, input editing, navigation and rendering; the host
owns catalogs, settings, admission, stores and every authority decision
(section 5).

### 1.1 The crate-set rule, from the product side

The dependency boundary is chapter 00's crate-set rule and chapter 06
section 3. `plakd-core` and the Worker crate use the facade for runtime
work; neither calls providers directly, runs a second inference loop, or
rebuilds canonical history from displayed text. Hosted runner and gateway
integrations use `plakous::runner` and `plakous::gateway`.

`crates/hosting/plakd-core/src/hosted/` owns line settings, the binding and
account vocabulary, the route capability registry, tool planning, product
rows and the projector, and, under `hosted/cloud/`, the object protocol and
the Home, Tree and Line actors. `crates/hosting/plakd-core/src/orchestration/`
owns the tree store and tree transitions. `deploy/cloudflare/host/` binds
them to platform events: requests, RPC, sockets, alarms and SQLite storage.
`plakd-wire-types` owns serialized vocabulary, not authority.
`plakd-runner` owns the runner machine, `plakd-gateway` the gateway service,
and `plakd-accounts` account identity and the home's secret files.

Each object owns one kind of state, and no object reads or writes another
object's storage (section 4.8):

- **Home** owns the home identity, the settings document and its revisions,
  runner pins, the session directory index, every browser socket, usage
  events, staged images and the session history index.
- **Tree** owns one root tree: its tree store, its product rows (section
  2.6) and its node lifecycle.
- **Line** owns one agent line's runtime session store and drives that
  line's single-agent turns through the facade.

A line builds its agent from the settings revision its tree recorded at
creation (section 4.1). A later settings push affects only trees created
after it; it never rebinds a running tree. Exact reopen uses the persisted
binding; current settings affect only new construction.

A single route registry, `crates/hosting/plakd-core/src/hosted/capabilities/`,
owns canonical route identities, aliases and route policy. It does not
select another route when an exact account is absent. Views are rebuildable
(section 2.6); the history index, usage events and logs are not recovery
authority.

## 2. Homes and files

Hosted session state lives only in Durable Object SQLite storage (section
2.2). The filesystem homes are the runner home on a runner machine (section
2.1), the gateway's home and state root (section 2.3), and the local-mode
state directory (section 4.6).

### 2.1 The runner home on a runner machine

`PLAK_HOME`, or `$HOME/.plak` when it is unset, MUST be absolute; a relative
value refuses rather than resolving against the working directory. On a
runner machine `plak-runner` keeps its state in `<home>/runner/`. The
layout and modes are owned by `crates/hosting/plakd-runner/src/home.rs`.

The runner home and every directory the runner creates below it are
private: owned by the effective user and mode 0700. A directory with group
or other permission bits is closed to 0700; one owned by another user, or a
path that is not a directory, refuses startup. The runner never follows a
link to place its own state.

The runner home holds:

- `runner.toml`, the operator's consent file (chapter 07 section 3.7). Its
  `roots` are absolute workspace roots a host may name; a workspace outside
  every root is refused. Roots are consent, not containment. `hosts` is the
  allowlist of host identities, written by `plak-runner allow`. Unset
  `path` asks a login shell once when the daemon starts; unset `home` uses
  the user's. Unknown keys, a relative root, an invalid host identity or an
  invalid `[edge]` table refuse the whole file. A missing file is the empty
  configuration.
- `runner-id`, the runner's stable identity, created on first use.
- One build directory per runner protocol. Builds of one protocol share it.
  Its `version.json` pins the protocol before any mutable state opens; a
  directory recorded for another protocol, or with incomplete identity,
  refuses rather than sharing owner floors. It holds the owner floors, the
  private socket directory and the detached daemon's log.

The daemon exits after its idle period with nothing to keep. Owner leases,
job retention and the call journal follow chapter 01 section 8.4.

The hidden `serve --local` serves a home-local runner under
`<home>/host/runner/`, keyed by protocol and separate from the machine
runner. No shipped host starts it, and `connect --stdio` never selects it.

### 2.2 Hosted object storage

Each object keeps its state in its own Durable Object SQLite storage. Each
object admits through one admission row that records its schema revision and
advances its durable generation (section 4.8). Admission migrates an older
schema forward one revision at a time inside the admission transaction and
never lowers a written revision. An object whose storage holds a revision
newer than the build reads answers `retry_later` without writing. Exact
table layouts and revision numbers are owned by the stores in
`crates/hosting/plakd-core/src/hosted/cloud/` and
`crates/hosting/plakd-core/src/orchestration/store/`.

- **Line.** One storage admission covers the line tables and the object
  protocol kernel; the line then takes its runtime session store over. The
  session store is the facade's `sessions-wasm-sql` store over the object's
  own SQLite (chapter 01 section 5.2): one session and branch, fenced by a
  durable generation on every open, with object bytes chunked below the
  platform's row limit. It keeps its own lease admission.
- **Tree.** The tree store owns nodes, attempts, mail and the product rows
  of section 2.6. The tree admits through its tree store.
- **Home.** Home keeps the home identity, settings revisions, runner pins,
  directory rows, creation and stop receipts, session lifecycle overrides
  (title, archive and delete), usage events, staged images and the history
  index. Usage events, staged images and history entries are bounded by
  age and count; the bounds are in Home's code.

Product rows and their views are written only under the record CAS of
section 2.6. Intent and tree-authority writes commit in the same object
transaction as the outbox rows they cause (section 4.8).

A session-store capacity refusal keeps its typed class through projection.
The transcript names the class (new work refused, or a running turn that
needs recovery) and the remedy, and never claims that compaction, a new
conversation or recovery reclaims space. The wording is owned by
`crates/hosting/plakd-core/src/hosted/storage_pressure.rs`.

**Transcript bounds.** The transcript view merges feed rows with anchored
operator intents. On row or byte overflow the projector deletes the oldest
rows down to seven eighths of both bounds, with one leading truncation
mark; rebuild trims identically. Orphaned nested activity is ungrouped. The
projector inserts keyed rows, replaces a call at its old key or trims,
touching changed keys only except on rebuild. Session deletion removes the
views. Historical projection diagnostics are content-free log events, never
notices or rows. Recovery updates the one canonical call row even if the
result follows a provisional terminal. The bounds are constants in
`crates/hosting/plakd-core/src/hosted/sessions.rs`.

### 2.3 Credentials

Provider credentials live only in the gateway. The host holds a gateway
caller key (`GATEWAY_KEY`) and never a provider key, token or refresh token
(chapter 04 sections 2.12 and 3.1). A line without a reachable gateway, or
without the key, refuses admission; there is no local credential fallback.

The gateway reads its home from `PLAK_HOME` like the runner and keeps
subscription state under the XDG state root. A relative `XDG_STATE_HOME`
refuses rather than resolving against the working directory. A
`state_root` in `gateway.toml`, if supplied, must equal the resolved XDG
root byte for byte, without canonicalization; serve and dry run refuse
before locking or creating state. API keys are home-scoped; the gateway
cannot redirect their shelf. Chapter 04 sections 3.1 and 3.2 own paths and
safe opens.

The Claude client installation identity uses the same hardened subscription
metadata owner, is created under a lock and survives logout and account
changes. Unsafe or malformed identity refuses rather than rotating it.

Direct API accounts are `openai`, `anthropic` and `xai-api`. `xai-api`
resolves the `xai` key slot; bare `xai` is refused as ambiguous, with a
repair naming `grok` and `xai-api`. These accounts never fall back to a
subscription. Each request revalidates its exact key generation. Replacing
the key changes the durable target identity; an old session cannot
silently replay under it.

**Hosted routes.** A hosted line calls OpenAI Platform Responses, Anthropic
Messages, xAI Platform Responses or OpenRouter on the template's wire (Chat,
Responses or Messages) through gateway v3 custody, and the Claude, Codex and SuperGrok subscriptions through the
login the gateway holds for the account. An `openai-compat` line calls the
home's one operator-configured compatible Chat endpoint through the same
custody: the settings document names the endpoint and its declared bounds,
the gateway pins the same exact POST URL, and a line refuses a gateway that
pins another. Its template binds a model literal without an effort or a
catalog. The Anthropic and xAI routes take a reviewed model and require
a template effort that model publishes; they bound input at the model's
working window and output at its own limit. Claude takes an enrolled model;
Codex and SuperGrok read their catalogs through the gateway, possibly
from Home's shared catalogs (Section 4.7). A subscription
line refuses an account whose gateway facts do not show current consent to
the pinned compatibility notice. Reviewed rows live in
`crates/hosting/plakd-core/src/hosted/capabilities/` and the provider route
code (chapter 01 section 6.3).

Every subscription catalog read, refresh and inference dispatch of a line
takes a permit from the request gate of the line's session construction.
Each root turn and compaction claims its own inference allowance from it,
sized for the round ceiling, the wrap-up round and replays, so a long-lived
Line object's turns never share one spent allowance.

Live facts can narrow effort, input and output limits; attempted expansion
is refused. Effort is explicit; a supported `none` is not omission. An
advertised effort is usable on the wire. Chapter 01 section 6.3 owns model
family rules, window measurement and provider-specific limits.

The working input window is the published price threshold when applicable,
else the full input window. Both are input tokens, not request bytes. Where
xAI supplies a shared context without an output limit, reserve the reviewed
response ceiling capped at half the context; the remaining context bounds
full input and the lower price threshold bounds working input. Reject an
oversized sum or output reserve. The first request's conservative byte
bound is not an attested token capacity (chapter 01 section 6.3).

Model-facing tool definitions are frozen construction data: exact reopen
keeps the session's presented tools, while new and explicitly rebound
sessions get current definitions (chapter 01 section 5). This does not
freeze old executor code; current executors must accept that presentation's
inputs. Other changes to a route's binding, such as its base instruction or
tool mode, carry no versioned profile identity and require a runtime format
epoch cut (section 2.5).

The API target and account are persisted together and checked on reopen,
rebind, child admission and workflow submission. Plak implements no harness
planning mode. Vendor plan tools record model-owned intentions; they do not
change session roles or tool authority.

**MCP and deployment secrets.** A hosted MCP server is reached over a
service binding or Fetch, and authenticates only with a named Worker secret
sent as a bearer token (section 4.8). Plak runs no MCP OAuth login and
stores no MCP login state. A server's binding and secret may not name the
Worker's own bindings, secrets or variables.

### 2.4 Session history index

A root line sends the user and assistant prose of each commit to Home's
history index, best-effort like usage recording. Home redacts
credential-shaped text, bounds each entry and the number of entries, and
deletes a session's history with the session. The index is a search aid,
not conversation, recovery or replay authority.

Every line offers the read-only `sessions_list`, `sessions_search`,
`sessions_read` and `sessions_query` tools. Home answers them in a
transaction it rolls back. `sessions_search` uses the full-text index and
falls back to a literal phrase. `sessions_query` admits exactly one
`SELECT` or `WITH` statement over the read-only views Home defines for it
and the full-text index, checked token by token with comments removed, and
bounds its rows and bytes. The admitted relations and bounds are owned by
`crates/hosting/plakd-core/src/hosted/cloud/home/history.rs`.

### 2.5 Versioned state

The hosted host has no native state directory, state key or product
database file. Its persisted state is the object storage of section 2.2,
versioned three ways:

- **Runtime sessions.** Line objects store runtime sessions under chapter
  00's runtime rules: the same schema, format epochs and current-and-previous
  epoch reads. A runtime format epoch cut is declared there.
- **Object stores and the object protocol.** Each changes revision in two
  phases (section 4.8): a build that introduces revision N+1 reads N and N+1
  but writes N, and a later deploy raises the write revision. Admission
  migrates older storage forward in place and never lowers a written
  revision. A store revision that a previous build cannot read is a
  rollback barrier: once an object activates on it, rolling code back
  requires a fresh hosted home. Before deploying such a revision the owner
  keeps a copy of the settings document (`GET /admin/settings`).
- **The settings document.** Home accepts only the settings document
  revision its reader names and refuses any other. Each accepted push
  gets the next settings revision; Home keeps every revision, and a tree
  reads the revision it recorded at creation (section 4.1).

The hosted home and tree stores and the object protocol carry no
compatibility claim across hosted homes. A change that is not an additive
revision starts a fresh hosted home.

Gateway and runner state follow their own version rules: the gateway
protocol serves its own and the previous version (section 4.7), and the
runner keys its state by runner protocol (section 2.1) with job retention
under chapter 01 section 8.4.

#### 2.5.1 The portable carrier

The facade's portable session history is the sole carrier of conversation
between lines. It holds one quiescent head's committed canonical history
and session-owned named values, plus the account and model its provider
replay material is bound to. It carries no live operation ledger, context
anchors, family artifacts or provider continuation. Provider-opaque replay
material (encrypted reasoning, thinking signatures, opaque items, native
compaction items) seeds the destination only when the destination binds
the same account and model; otherwise it is stripped. The facade validates
neutral content and creates a genesis in the destination (chapter 01
section 5.10). The carrier is `crates/plakous/src/sessions/portable.rs`.

On the hosted host the carrier moves history only within one home. A seeded
tree create records a `HistorySeed` naming the source line, its exact head
and the seed commitment `history_digest`. The commitment covers the source
line and head, the replay account and model, every segment identity in order
and each named value's canonical bytes; it excludes the destination create.
The destination line fetches the source line's export of that head and lets
the facade install it only if its commitment equals the recorded digest
(chapter 03 section 14.4). A mismatch or an unexportable head settles the
line `seed_refused` and reports `TreeRequest::SeedRefused` to its tree; a
transient export failure backs off and retries.

Seeding never runs historical tools, children or workflows. The destination
starts with no provider continuation. The carrier is never excerpted to fit
a window; capacity for the seeded history follows chapter 01 section 10.

The owner backs up and restores a session with the session export document
(section 3.1). Home writes version 15: the format, version and kind envelope
(`crates/hosting/plakd-wire-types/src/session_export.rs`), the exporting
home's id, the session id, its title, the root's fork source (committed head,
settings revision, frozen profile epoch and composition, runner placement and
workspace, projected root transcript rows) and the root line's export of that
head with its seed commitment (`crates/hosting/plakd-core/src/hosted/cloud/home/export.rs`).
A session exports only while its tree has no active turn or unresolved
command and its root line's head has no unsettled background process.

The document keeps only the root conversation. Subagents, their lines and
histories, the tree's attempts, mail and waits are not exported or restored:
seeded creation builds a tree with only a root node, and no carrier restores
a child's history together with the tree state it belongs to.

Import restores a document as a new session of the home that wrote it,
through the seeded creation a fork makes. Home refuses a document of another
home, since its binding names that home's settings revision; a runner name no
longer paired with the document's machine; a settings revision the home no
longer keeps; and a workspace the runner's `workspace.validate` refuses. A
runner that does not answer leaves the check to open, as for creation
(section 4.4). Home stages the document's root export in its own storage
under the seed `(line, head, digest)`. A seeded line reads the history from
Home's stage before asking the source line, so a restore works after the
source session was deleted, and still admits it only if its commitment
equals the recorded digest; a tampered history settles `seed_refused`. The
stage is dropped when the last session restored from it is deleted.
Importing the same document twice creates two sessions.

Readers admit version 15 and the previous version 14, native `plakd`'s, by
envelope only. Home restores only version 15; a version 14 document is
refused with that reason. Sessions of a retired hosted home are not moved into
a fresh one.

#### 2.5.2 Session lifecycle: rename, archive, delete

Rename, archive and delete are wire requests to Home (section 4.4). They
name a session by its id; Home resolves the owning tree from its directory
and answers `unknown_session` for any other id.

Rename sets or clears a Home title override, not the generated title,
binding or history. A title is at most 128 Unicode scalars and 512 UTF-8
bytes, has some non-whitespace and no control characters, and is never
trimmed or truncated (`validate_title` in
`crates/hosting/plakd-wire-types/src/wire/lifecycle.rs`). An invalid title
answers `invalid_title` with its closed reason.

Archive sets or clears the archive override. It is reversible, starts and
stops no work and repeats as a no-op. Directory reads omit archived
sessions unless the request includes them.

Delete refuses `busy_session` while Home still has undelivered requests for
the tree, or while the tree does not agree to close for deletion. A root
prompt its line has not started is withdrawn first (section 4.1), and a
turn the root line already ended has its unacknowledged facts delivered
to the tree at once rather than after the line's redelivery backoff; Home
waits up to five seconds for either to close the tree. Once
both pass, Home commits the deletion, removing the session's directory row,
history and lifecycle state. Only after that commit does Home
ask the tree to forget itself, which erases the tree and its lines. If that
request fails, the session stays deleted and the object storage is kept.

### 2.6 Intents, views, and the projector

Plakous alone decides what ran (chapter 01 section 5.11). The session
projection stores intents and feed-derived views; no row is both. The Tree
object keeps both for its root tree; the projector code is
`crates/hosting/plakd-core/src/hosted/sessions/projector/`.

Write immutable intents before dispatch under the deduplicated command,
workflow or create identity (or a product-local identity). A result does
not mutate an intent. Only the projector writes views; deleting the views
and their cursor permits rebuild. Intent writes and queue edits share the
record CAS. No delivery, terminal, drain or workflow journal duplicates the
feed. Product and tree join after tail projection only: the tree retains
the result-mail batches named by still-pending root command ids and
withdraws every other unconsumed batch of the session with its mail unread
(section 4.2).

The creation intent owns id, workspace, title, lineage and construction.
Branch facts and their requests create successors. The record's node is
written once. Freeze the root profile at genesis for rowless trees and use
persisted epochs when rows exist. Freeze root tools once, at first runtime
create for the exact template tuple, and copy them to successors without
rewriting. The runner identity copy is display only. Lifecycle flags and
labels are revision-fenced and excluded from runtime saves. The immutable
construction locator is set once, not the applied head. An existing view
wins even if its head is absent; without views, use the construction
locator to find genesis.

Read `first_prompt` from the first user row; never store it separately.
Write queue revisions, submissions, workflow requests, notices and
attention receipts as intents. A workflow binds exact source, selection or
reason and operation id. The runtime owns admitted unsettled work; only its
settlement completes it. A discarded binding remains permanent. The last
root view records the command, outcome, exact plain prompt when known and
whether later history committed; successors inherit it. Count root
acceptance, distinct prepared or result call ids and each compacted
settlement once. Retention rebuild restarts the counters; normal successor
seeding inherits them.

Join pause causes by request identity and anchor; the newest wins. Hosts
write anchored pause and suppression intents when no feed fact supplies
them. Idle interrupt, a failed or discarded wake, wake cancellation or a
capacity stop, and root quota failure suppress a wake. A later accepted
user prompt or the exact recorded loss continuation clears suppression only
without an intervening suppression intent. Record ordered interrupt and
continuation intents at the applied cursor even without tree rows. Closed
cause and decision vocabularies refuse unknown fields (chapter 03 section
14.1). Wake reads use the joined pause and suppression, not session columns.

Queue visibility and locks join raw intent and command facts; never persist
that join. Acceptance consumes the exact revision. Rejection unlocks it; an
edit creates a new drainable revision. Only an unresolved submission locks
an item. Decisions use the join; writes use raw state. Permanently bind a
submission id to kind, exact bytes, time, revision and target.

**Successors.** A rebind or fork commits its immutable intent first. The
source cursor transaction joins the branch fact and publishes binding,
notices and successor intents together. Seed exact target views at the
branch unless retention or a refused seed needs a rebuild; never overwrite
an existing cursor, inherit source clear joins or take later source work.
Derive the successor's create operation deterministically from the workflow
id (`new_session_create_operation_id` in
`crates/hosting/plakd-core/src/hosted/sessions.rs`) and use the branch commit
time. Replay never rewinds a projected target. A refused page publishes
nothing. A deleted target with a retained identity settles without
resurrection. A clear reserves an empty successor and stable identities
before create, copying no conversation or notices; withdrawal requires
proof that no runtime exists.

**Row provenance.** Each persisted field has exactly one source: (a) a feed
record including its commit stamp, (b) a bounded checkpoint read, (c) an
intent join, or (d) an anchored host notice in the product lane. A
live-only field is absent from persistence and every rebuild. Root and
child rows share canonical order and assembly for prose, image chips,
visible reasoning, mail and calls; adapters own ordering, lineage, process
subjects, compaction identity and stamps. Hidden reasoning adds no display
boundary. Streamed partial output and thinking elapsed time are live only.
Interrupted output restores only its marker. Assistant text and visible
reasoning follow committed history, keyed at the round's completed provider
decision before its calls. User text comes from committed prompt history;
time comes only from the exact accepted submission. Steering rows come from
application, never acceptance.

Tools take identity, lineage, exposed name and subject from operation facts
(or the committed call block before preparation); absent subjects use the
same redacted bounded argument formatter. Canonical name, detail, failure
and wait timeout or result fields come from the committed call and result.
Kind derives from the canonical name. State follows the newest operation or
closing terminal; dispatch and exit commit stamps supply elapsed and waited
time. A cell's settled subject counts retained distinct child effect rows,
partial if retention lost any. A provider-hosted call has no local
operation; its committed same-item result settles it and it counts once.
Process jobs take identity, outcome and timing from operation facts, exit
status from the terminal and subject from redacted starting arguments.

Compaction uses the runtime workflow identity derived from operation and
exact source; the live row uses the projector's call id and settles in
place, never from a random id or another row. Workflow admission and
settlement provide timestamps, state, typed failure and outcome; Compacted
supplies token and pass figures. A lasting capacity warning requires an
anchored host notice. Retries are host notices, not feed commits.
Workflow settlement owns compact notices, command rejection owns queue
notices, and other product notices use intents.

A turn notice joins terminal claim, cause, round completion and steer
clause with the canonical terminal at that checkpoint (section 4.2).
Abandonment supersedes pending recovery when it is included in the terminal
or proved by a later closing history note with no terminal and no remaining
open work. Key it once at its first report. Requested cancellation shows
interrupted instead of recovery. Error rendering classifies only the typed
model kind; missing or unframed kinds show raw text. Bounds consider
anchored product and runtime rows in key order; only projection trims.

Redact and bound on write and on every read. New bounds apply to older rows
on read without schema change, rebuild or write; recorded size changes only
on rewrite.

The pure projector sees ordered feed facts, the intent snapshot and bounded
read-only facade checkpoints, not clock, configuration, environment or live
events (chapter 01 sections 5.11 and 12). It reads the page before intents
and skips applied facts. A missing required read refuses the page. Commit
changed views and the cursor by CAS; retry a busy or moved cursor without
publishing uncommitted data. Sibling facts only advance the cursor unless
branching here. Inherit notices strictly below the branch. The same
projector handles live line facts, open, recovery and rebuild. Emit only
newly settled or changed calls. Streaming does not wait on projection.

**Rebuild from empty.** With a complete feed and checkpoints, rebuild equals
incremental projection, including sealed reasoning. Recurse through source
lineage and notices strictly before the branch, then branch and target
facts. If a checkpoint was pruned, try the entry identity at head; missing
means earlier output was not retained. A behind-retention rebuild seeds only
its branch's current head and bounded tail, adds a leading truncation mark
and restarts counters from the floor. Retained activity cannot precede or
evict the seeded tail. Without creation, only the runtime identity derived
from the create operation proves creation.

**Ordering product rows against runtime rows.** The immutable `RowKey` is
anchor, lane and ordinal. Runtime rows use the deriving sequence, runtime
lane and row order; replacing a call keeps that key. Notices use the applied
cursor, product lane and store counter. A notice follows what its author
could see, before later facts, even on rebuild. Keys, not call ids,
distinguish committed rows. Truncated calls leave tombstones until turn end;
a late result cannot restore or recount them.

The shared presentation schema keeps original keys and a scope-local
revision. The header and truncation sentinel use (0, runtime, 0) and
(0, runtime, 1). Provisional keys start at anchor 2^63, are attachment-local
and never persist. Semantic tool identity retains expansion, detail and
timing across replacement. A pending notice keeps its provisional identity
through reload, sorts after committed rows and deduplicates by durable
intent id. Apply atomic, ordered, disjoint, bounded patches only to the exact
scope and baseline with an advancing revision; a refusal keeps the baseline
and requests a fresh snapshot. Revisions are not durable cursors. Exact
fields, bounds and repair ordinals are owned by `plakd-wire-types` and
the hosted presentation code.

**Exactly-once submission.**

1. Persist exact command bytes or the workflow request before submit; the
   acknowledgement watermark is not its outcome.
2. After a reset, project to tail under the new lease before sending. A
   present fact settles first. Otherwise an immutable anchor below the
   retained feed consumes silently; never fabricate a fact, counter, notice
   or successor deletion. A newer unresolved command retries only its exact
   bytes and identity and uses its recorded result, never another
   execution. A steer cannot change target. A host wake is withdrawn with
   its item and unread batch and never resubmitted. A workflow is withdrawn
   with one named retry notice and never resubmitted.
3. After tail projection, an accepted Duplicate with no acceptance and a
   nonzero retained floor consumes regardless of the acknowledgement
   watermark; with a full feed it is an integrity refusal. Reclaimed also
   consumes. These atomically remove the item with one result-lost notice
   and no new runtime row or counter.
4. A recorded refusal settles from the feed. A definite unrecorded command
   refusal removes the submission, not the item. A definite synchronous
   no-commit workflow refusal requires a tail pass proving no fact, then
   removes only that request and marks its permanent binding discarded
   under CAS; even an identical replay then refuses. OutcomeUnknown stays
   pending. Paid compaction is not resent after admission; only the runtime
   closes it.

A new root, steer or workflow requires the cursor at the last observed tail.

## 3. Operator surfaces

The operator administers a hosted home through the owner admin routes and
runs the gateway and runner machines through their own command lines. There
is no host command line: the host is deployed and configured, not invoked.

### 3.1 The owner admin routes

`/admin/*` is home-owner authority (chapter 04 section 2.12). Ingress
(section 4.5) authenticates it apart from browser traffic and refuses it
with an `Origin` header, a query string or an upgrade. Home rechecks the
owner identity and its expiry before acting and again before committing a
change that read a request body. The routes are owned by
`deploy/cloudflare/host/src/ingress.mjs` and `deploy/cloudflare/host/src/home.mjs`:

- `GET /admin/settings` returns the current settings document and its ETag,
  the quoted settings revision. Before the first push the document is
  `null` and the ETag is `"0"`.
- `PUT /admin/settings` pushes a whole `HostedSettings` document. It requires
  one strong `If-Match: "<revision>"`; without it the answer is `428`. A
  stale revision answers `412` and changes nothing; an invalid or oversized
  document answers `400`. Success answers `204` with the new ETag, wakes the
  wire's settings readers and closes every socket of a principal the new
  document no longer allows. Settings documents cannot set runner pins.
- `GET` and `POST /admin/gateway/status` are the owner's view of the gateway
  readiness read of section 4.7.
- `POST /admin/runners/<name>/pair` proves a candidate runner pairing over
  the live relay and records the pin only if the pin did not change while
  the proof ran (section 4.8). Without the relay binding, home identity or
  hosted endpoint key it answers `501`; a failed proof answers `422` with
  the reason; a concurrent pin change answers `409`.
  `POST` or `DELETE /admin/runners/<name>/unpair` removes a pin, answering
  `404` for an unknown runner and `409` when the pin cannot be removed.
- `GET /admin/diagnostics` reports this build's id, Home's id, generation
  and store revision, the wire, runner and export versions it speaks, the
  settings revision, the gateway's reachability and accounts, each paired
  runner's presence and last known roots, and each listed session's
  directory state, whether Home holds an undelivered request for its tree,
  and that tree's consecutive redelivery failures. It reads Home's own state
  and the bounded gateway and relay reads of sections 4.7 and 4.8; it wakes
  no tree or line.
- `GET /admin/sessions/<session>/export` answers the session's export
  document (section 2.5.1). An unknown session answers `404`; a session whose
  turn, command or background process holds its root's head answers `409`.
  Refusals carry `{error, message}`.
- `POST /admin/import` restores an export document as a new session
  (section 2.5.1). It answers `200 {kind: "created", session, tree_id}`, `202
  {kind: "pending", tree_id}` while the new tree has not acknowledged its
  genesis, `409` with the refusal, `413` for an empty or oversized body and
  `422` for a document this home cannot read.
- `PUT /admin/test/runner-pins/<name>` stages a runner pin without pairing
  proof. It exists only when the deployment enables `HOME_TEST_HOOKS`;
  `check-config.py` refuses that variable outside the `preview` environment.

An allowlisted browser principal may also read the settings document and
push one with `PUT /api/settings` under the same `If-Match` rule, but a
browser push MUST NOT change `principals`: the allowlist changes only through
the owner's route, so a browser session can neither lock itself out nor
widen access.

### 3.2 Help and authority wording

Help for `plak-gateway` and `plak-runner` is static. It prints to standard
output and exits zero before either executable resolves a home, reads
configuration or contacts a service. A remedy the product prints names a
command that parses.

Text that tells an operator or a model what agents can do never claims
containment. Process tools run with the runner user's full authority on
every supported platform (chapter 04 section 2.3). Such text says that *by
default* nothing pauses a call to ask the user first: the qualifier stays
because a coordination effect can still require an explicit decision. The
identity tail's execution sentence (section 6.2) carries the same qualifier
for the same reason.

### 3.3 The `plak-gateway` command line

`bin/plak-gateway/src/main.rs` owns the closed grammar over
`crates/hosting/plakd-gateway`. The leading group word `gateway` is accepted
and dropped, so `plak-gateway gateway serve` runs `serve`. Every verb
resolves the home and makes it private first.

- **Service verbs** run against the home's own service files: `init
  [--tcp IP:PORT]`, `serve`, `status [--dry-run]`, `check [--json]`,
  `doctor`, `caller add|list|rm|rotate`, `disable [--account] [--caller]
  [--cut]`, `enable [--account] [--caller]`, `drain` and `audit [--since]
  [--caller]`. Their semantics are section 4.7.
- **Account verbs** go to this home's running service over its local admin
  link: `accounts [ACCOUNT]`, `login ACCOUNT`, `logout ACCOUNT [--local]`,
  `refresh ACCOUNT`, `key set|clear ACCOUNT`, `key status [ACCOUNT]` and
  `remove ACCOUNT [--yes]`. Their semantics are section 8. An account verb
  with no running service fails; it never opens the credential store
  itself.

`caller add ID --source NET...` requires at least one source network.
`--relay` and `--admin` each take an exact account, `<kind>/*` or `*` and
may repeat; without `--relay` the caller may relay for every account.
`--key-out FILE` writes the issued key to a file.

`plak-gateway` installs no service definition. A deployment writes its own
unit with its own tooling.

### 3.4 The `plak-runner` command line

`bin/plak-runner/src/main.rs` owns the closed grammar over
`crates/hosting/plakd-runner`. The leading group word `runner` is accepted
and dropped, so a host dials `<command> runner connect --stdio` the same way
it dials `<command> connect --stdio`.

- `serve` serves this machine's runner daemon in the foreground until it is
  idle (section 2.1).
- `connect --stdio` bridges standard streams to the daemon, starting it when
  absent; this is what a host's SSH command runs. `connect --edge` runs the
  outbound edge uplink to the relay; to a relay that asks, it reports the
  jobs running on its daemon's lines and the machine's load and memory once
  a minute, for presence only. Exactly one of the two is required.
- `allow HOST_ID [--edge-key KEY]` adds the host identity to the
  `runner.toml` allowlist, keeping the rest of the file as written. With
  `--edge-key` it also pins that host's edge public key; this requires an
  existing `[edge]` table. Consent is written under a lock and only when it
  changed, and the updated file must still parse.
- `edge-key generate FILE [--replace]` exclusively creates a private mode
  0600 endpoint key file and prints only its public key; only `--replace`
  atomically replaces an existing safe file. `edge-key public FILE` prints
  the public key of an existing pair. Neither follows links or prints
  private key bytes.
- `ps` lists the lines and jobs this machine's daemon holds, without job
  bodies. `status` prints the runner home, the build identity, the
  configuration path with its root and host counts, the edge uplink, and
  then `ps`.

A runner binds only a host of its runner protocol (chapter 01 section 8.4).
Pairing, consent and the edge carrier follow chapter 04 section 2.9 and
chapter 07 section 3.7.

### 3.5 Exit status and output

Both executables exit 0 on success, 2 on a parse error, and 1 on any other
failure, writing one line prefixed with the executable's name to standard
error. Diagnostics never echo a key, token or pasted credential. Gateway
`audit` prints bounded metadata only (section 4.7), and `key status` prints a
key's source and fingerprint, never key material.

## 4. Sessions and the host

### 4.1 Turns

A line builds its agent from the settings revision its tree recorded at
creation (`Home.settingsAt`): the node's template supplies the model and
effort, the settings prompt is compiled into the harness plan, and
`max_model_rounds` bounds each turn. The tree sends the node's granted
topology tools with the create; the line presents them directly and each call travels to the tree through the outbox
(section 4.3).

A hosted line compiles the Direct composition, or a template's `js-ptc`,
`py-ptc` or `native-ptc` composition (section 6.5); `plakous-default`
follows the model's row, and `py-sdk` refuses line settings. Template tool
selections the route or deployment does not support, a template without a
paired runner, an `openai-compat` template in a home whose settings name no
endpoint, and native mint configuration on a spawned
child all refuse line settings rather than being skipped
(`crates/hosting/plakd-core/src/hosted/line_settings.rs`). A template's
optional tools qualify per route as the native host's did
(`crates/hosting/plakd-core/src/hosted/tool_plan/route.rs`): `web_search`
everywhere but `openai-compat`, `web_fetch` on `claude` and `anthropic`,
`x_search` on `grok` and `xai-api`, `image_gen` on `codex`, `openai`, `grok`
and `xai-api`, and `fetch_url` everywhere. The hosted wrappers and
`image_gen` call the configured route's own ports, which subscription routes
relay through the gateway; `fetch_url` runs over the isolate's Fetch. The
settings
document's `line_tools`, else the deployment's `LINE_TOOLS` document, adds
MCP servers, Code Mode and external agent tools per template (section 4.8).

A turn settles only on a published feed fact naming its command: its
`CommandRejected` or its single `TurnTerminal`. A start the runtime refused
without recording it is retried with exponential backoff, or after the
session is released and reopened when the driver shut down, and is
re-issued under the same command id. After a bounded number of consecutive
refused starts without a retry hint, the line settles `refused` and reports
`TreeRequest::LineRefused` with its reason; the tree holds the node for
recovery. For a root, the tree withdraws every root command the line had
not settled, keeping a receipt the line already gave, and posts one error
row naming the reason with the recover remedy; no feed fact is fabricated.
The session is then idle and deletable, and the root takes no command until
the operator's recover reopens its line. A transient
configure failure (settings read, gateway custody, discovery) backs off
without counting toward that bound; a deterministic configure refusal
refuses the line at once. A refused session open refuses the line at once
when no retry can change it: it names a frozen binding input the current
configuration reconstructs differently or another provider account, or its
kind holds until something outside the line changes (invalid input, not
found, pruned, identity conflict, not the line head, line ended, bootstrap
required, unsafe store path, integrity, incompatible build, internal). An
open refused only because the selected credential cannot produce fresh
runtime authority now (awaiting the credential, unavailable, unreachable,
timed out or stale), with no changed binding input or account, is an
outage of the credential's authority: it backs off as a transient configure
failure does and never counts toward the bound. While a root's unstarted prompt waits on
such a backoff, the line reports it to the tree once per command, and the
root's transcript shows one retry notice that gives the redacted reason and
says plak keeps retrying; the notice goes when the prompt starts, settles
or is withdrawn. An interrupt while no root turn runs withdraws that prompt
unless the session's feed recorded its start, and the tree withdraws it as
a deleted follow-up. Any other open failure, including one of
the line's own session store, backs off and counts toward that bound. A
reset after dispatch reopens the session, which
reattaches to the gateway v3 response journal (chapter 01 section 5.5);
without journal evidence the round settles as an abandoned model request.
It is never redispatched.

A model refusal settles the turn but does not fulfill the request; the
host never retries, falls back, clears or dispatches automatically.

### 4.2 Resume and recovery notices

Reopen is projection, exact open, projection, then settlement, including
after an object reset:

0. Project to the observed tail lease-free to name the exact branch head.
1. Open its recorded construction under a fresh lease; the runtime feed owns
   closure (chapter 01 section 5.5). Repeat step 0 once on a stale head, then
   refuse contention rather than reporting recovery required.
2. Project through the post-open tail.
3. Settle under section 2.6. A refused pass changes nothing. Keep ordinary
   exact commands until they drain; never replay workflows or wakes.
   Discarded identities and below-retention intents produce no notice.

Product delivery is not tree settlement. Reconcile only after a successful
feed pass: retain the batches of pending user command ids and withdraw
other unrecorded batches with their mail unread (section 2.6). A stale view
never overrides the exact head. Reclaimed consumes without rerun, count or
pause. A definite refusal reports that the prompt was not admitted, not a
completed turn or recovery.

**Terminal rows and recovery notices.** Derive them from the committed fact
or checkpoint, never from live authority. Join nonempty final text with
blank lines unless it already ends with a newline. A completed turn whose
queued steering was not applied says so in one recovery notice; an
abandonment has its own line, with one claim and cause and, if applicable,
a clause that queued steering was not applied and is not retried. A plain
recorded failure or cancel adds nothing more. Failed, Refused and
RecoveryRequired use their committed error unless an abandonment report
replaces recovery pending. Capacity commits its error, pause and head
together. The commit that closes a fenced root turn carries no fact of its
own: its closing note, in a record with no `TurnTerminal`, marks it, and the
notice is derived from the abandonment the turn's `RecoveryRequired`
terminal now carries unless that terminal already published it. The
wording is owned by `crates/hosting/plakd-core/src/hosted/projection_text.rs`.

No terminal evidence means an unknown outcome. Projection debt alone is not
a fence. A pause holds prompts waiting at its start; the newest anchored
cause supplies its note.

Plakous schedules compaction, sendability and at most one follow-on (chapter
01 section 10.3). Leave unsent prompts queued and paused after a fold
refusal, with the exact outcome and remedy. A definite failure cannot
follow on; a retry is new paid work.

### 4.3 Topology and call detail

The tree owns topology (chapter 03 section 16). A line keys each topology
call by its turn and provider call id and sends it to the tree as
`TreeRequest::Topology` through the outbox; the answer comes from the tree's
receipt or, for a parked wait, its later wait result. Operator topology
requests on the wire travel through Home's durable outbox to the tree;
close and interrupt of a node are checked against the attached node's
topology grant. Operator mail reaches the root as a root
submission: urgent mail steers a running turn, otherwise it queues.

**Call detail.** A request names the attached session and a call,
optionally a child node of that session's tree. The tree names the line
whose session holds the call and, for the root, its retained transcript
row; that line reads the call from its own committed canonical history.
Home answers with one `call_detail` observation: the canonical call when
the history holds it, else the root's retained preview row marked
incomplete, else `unavailable` with a reason. A child has no preview
fallback. No other session's history is ever consulted. Both sides are
redacted and bounded, and Home cuts the sides until the frame fits the
socket. Trailing Sources links are parsed from the output only. The rules
are owned by `crates/hosting/plakd-core/src/hosted/cloud/call_detail.rs`.

### 4.4 Wire protocol 14

The host serves client protocol **14** only, with no negotiation, on the
authenticated `/wire` WebSocket (section 4.5). Wire values belong to
`plakd-wire-types`, the protocol 14 dialect to its `v14` module and the
shared envelope to its `wire` module;
they are vocabulary, not authority. Home decodes each text message exactly
as one protocol 14 frame (`crates/hosting/plakd-core/src/hosted/cloud/home/wire.rs`)
and the Worker's socket code in `deploy/cloudflare/host/src/wire.mjs` carries
the frames. The [protocol 14 contract](../protocol/14/README.md) describes
newest-first history, retained replay, keyed appends, addressed repair and
attachment loss accounting.

- **Framing.** One JSON object per WebSocket text message in both
  directions, each carrying `frame`, bounded in bytes. Image bytes travel as
  `blob` frames sent before the intent that names them; Home stages them
  bounded per blob, per connection and in total, and refuses a malformed,
  oversized or excess chunk with `blob_refused`. Unknown fields refuse.
  Intents and observations are snake-case tagged objects; every integer a
  frame carries is 64-bit at most.
- **Handshake.** The client's first frame is `hello`. Home answers `welcome`
  with protocol version 14, its binary id, its host generation, the state
  key `hosted:<home id>`, no capabilities, no extension and no session, or
  `refused` (`version_mismatch` or `malformed`) and closes. A client that
  sends no `hello` within the handshake deadline is closed. Compare host
  generations for equality only; the generation advances on each Home
  activation because the earlier activation's live cache is gone. A
  hibernating socket keeps the generation it was welcomed with and refreshes
  its view on wake.
- **Requests.** Each request id gets one answer. Acceptance into the mailbox
  or outbox is not execution; effects arrive as observations. A refused
  request did nothing; an unknown outcome is separate and is never resent
  automatically. Requests and intents the hosted Home does not serve answer
  `unsupported` without effect; this includes configuration,
  credential, login, terminal, approval, reload, account-choice and profile
  operations. A submission (prompt, follow-up or steer) requires a client
  draft id, a canonical UUID; Home binds it to the exact text and image
  digest, and a reuse with different input is refused.
- **The session directory.** Home serves every session of the home by id on
  one connection, which holds at most one node attachment and one directory
  watch. `list_sessions` reads Home's directory index, newest first, with
  optional runner, workspace and archived filters. `watch_sessions` sends a
  snapshot of every row and then the rows that change; a second watch is
  `one_in_flight`. Tree objects publish directory rows to Home as
  latest-wins projections fenced by tree revision, after every delivery,
  also one that fails after earlier messages committed; a missing row is a
  tombstone whose revision still fences delayed updates. Rows report
  `environment: host` and never `hosted_elsewhere`. A row is `resident`
  unless its session is archived: Home holds every session it lists, and an
  attach wakes nothing. A row's `profile` names what its session was
  created from: the profile a creation named; else the root template a
  creation named; else the named profile the default was, also under a root
  model override. Home's creation record decides a template; a row that
  neither it nor the tree names carries no `profile`, rather than a guess.
  Directory reads never open a tree or a line.
- **Creation.** `new_session {runner, workspace, profile?, request_id}` is
  idempotent on `request_id`. Home reserves one tree per creation request
  and answers `created` only after the new tree's committed genesis receipt;
  a replay returns the same result, and differing input cannot reuse the id.
  A creation may carry an inline root template, model and account choices
  instead of a profile ([§4.4.1](#441-session-account-choice)). Every hosted
  session names a paired runner; there is no `local` placement. Before
  reserving, Home asks the paired runner to `workspace.validate` the
  workspace as spelled and refuses the creation with
  the runner's verdict, naming the canonical spelling when it has one; a
  runner that is offline, unrouted or without the workspace verbs leaves the
  check to the runner when the session opens the workspace. A replayed
  `request_id` returns its recorded result whatever the verdict.
  `session_options` reads the paired runners with their known presence, the
  profiles, one row per settings template, the gateway's accounts by
  provider kind and an optional workspace probe. A template is ready when the
  gateway reports its kind's default account ready, the account a session
  binds without a choice, and not ready, with a reason, when it does not. A
  profile row names the kinds its root and cards bind. Home reads the accounts from the gateway's account list
  for at most two seconds; a gateway that does not answer in time leaves the
  answer without accounts and every template not evaluated. The model catalog
  stays empty.
- **Attach.** An attach names a node of a tree this Home owns; any other is
  `unknown_node`. The owning tree renders the bounded committed viewport and
  Home relays it. An exact retained committed revision can be reused; an
  unavailable revision or a live gap gets a fresh snapshot. Home frames live
  text against a bounded, evictable segment; recovery never invents missing
  text. A root attachment may open one child's transcript: Home sends that
  child's snapshot and then patches scoped to the agent on the same
  attachment, re-baselining when a patch cannot apply, and leaves the root's
  own view unchanged. Older history and exact row slices are separate reads.
  `attachment_status` reports delivery counters.
- **Quit, release and stop.** `quit` detaches the attachment and never ends
  the session. `release_session` only unloads the connection's interest; it
  answers `released`, or `resident` while the root turn runs. `stop_session`
  names a session, not an attachment, so a session nobody attaches can be
  stopped; it interrupts the exact running root turn through the tree's
  durable outbox and answers `stopped`, immediately when no root turn runs.
  Interrupt on an attachment does the same for its observed root turn.
- **Socket state.** Socket metadata holds identity, expiry, attachments,
  cursors and bounded delivery accounting, not transcript text or queued
  requests. The earliest socket identity expiry is a durable timer; Home
  sweeps expired sockets on alarm and checks expiry before each message.
- **Schema.** The `plak-wire-schema` executable of `plakd-wire-types` prints
  the protocol 14 JSON Schema (draft 2020-12) derived from the serde types
  themselves, with `wire_version`, a null binary id, `client_frame`,
  `host_frame` and their shared `$defs`. A client checks its frames against
  the build it speaks to. The pinned schema is the contract test fixture in
  `crates/hosting/plakd-wire-types/tests/`.

#### 4.4.1 Session account choice

A template names a provider kind (chapter 03 section 1). In the hosted
settings document that kind is also the account: each node binds its
template's kind's default account at the gateway, and a spawn binds its
child's template the same way. `new_session` may carry at most one
`accounts` choice per kind, which rebinds every frozen template of that kind
before the epoch digest is taken, and an inline root `template` and `model`
instead of a `profile`. The inline model must be the template's model and its
account must be of the template's kind. A session fork binds its source's
frozen epoch and refuses another account. The hosted host refuses every
`ChooseAccount` or profile-apply request as `unsupported`, and it never falls
back to another account or route.

The product session record keeps `account_choices`, the non-root account
per kind, and a rebind workflow request can carry the choices a profile's
fill gives its successor; omitted keeps the source's. The hosted creation
path writes none: its choices live in the frozen epoch. The last-root-turn
view records the newest root turn on the followed lineage, which is what a
continue on another account would read. The protocol 14 vocabulary for
account choice (`AccountChoices`, `ChooseAccount`, `AccountChoiceRefused`,
`TurnLifecycle.usage_limit`) is defined in
`crates/hosting/plakd-wire-types/src/accounts.rs` and
`crates/hosting/plakd-wire-types/src/v14/`.

### 4.5 Ingress

The Worker authenticates every served asset and route before it reaches an
object; objects are reachable only through the Worker's bindings. Chapter
04 section 2.12 owns the security model. Ingress is
`deploy/cloudflare/host/src/ingress.mjs`; an incomplete deployment
configuration refuses every request with `503`.

- **Browser traffic** requires HTTPS on the exact configured web origin.
  Only `GET` and `HEAD` are served, plus `PUT /api/settings`,
  `POST /api/gateway/status`, `POST /api/gateway/account/<account>`,
  `POST /api/runners/<name>/dirs` and the session reads
  `POST /api/sessions/<session>/<route>`, which require the app's own `Origin`.
  No API route takes a query. The
  `/wire` upgrade requires `GET`, the exact `Origin` and no query. Ingress
  verifies the Cloudflare Access assertion (signature, audience, issuer and
  expiry) and passes only the verified principal and expiry to Home as call
  arguments, never client headers. Home admits only principals the
  settings document allows. For a successful `openWire`, Home issues a
  short-lived single-use ticket; the Worker redeems it over the private Home
  fetch, and Home consumes the ticket and rechecks admission before opening
  the socket.
- **Admin traffic** under `/admin/*` uses a separate Access application
  with its own audience and requires the owner's service token (section
  3.1).
- **Assets.** With an assets binding, the operator-supplied web build is
  served after the identity check, forwarding no identity or session header,
  with restrictive security headers and no CORS. A cross-origin redirect is
  refused, and a stray service worker path gets a self-removing worker.
  `check-config.py` refuses an assets block without `run_worker_first =
  true` or the single-page-application fallback.
- **Browser API reads.** `GET /api/gateway/status` is the gateway readiness
  read, with `GET /api/gateway/accounts` and
  `GET /api/gateway/account/<account>` as its account list and per-account
  forms (section 4.7). `GET /api/runners/status` reports each paired
  runner's live relay presence, unknown when the relay cannot say, with
  the machine load the runner last reported to the relay and the roots its
  last directory listing named, and
  `GET /api/settings` returns the settings document and its ETag.
- **Runner directories.** `POST /api/runners/<name>/dirs` is the workspace
  picker's read. Home binds the paired runner as an instance of its own,
  sends one `workspace.directories` read (chapter 01 section 8.4) and
  closes the connection; it owns no line and transfers no owner. The
  runner alone decides what is listed. Home passes on only entries below
  the roots the runner named, and remembers those roots until the runner is
  unpaired. An unpaired name answers `404` and a body outside its bounds
  `400`. A runner that does not list, did not answer or refused the prefix
  still answers `200` with an empty listing that says which, so a client
  falls back to a typed path.
- **Session reads.** `POST /api/sessions/<session>/<route>` serves the
  Files, Changes and Processes views of one session, `POST` only. Each body
  may name `node`, a child agent id; without it the read is of the root.
  The browser never names a runner or an absolute path: Home takes the
  runner and the workspace root and working directory from the session's
  directory row, a child's line from the session's Tree, and pins every
  request to them. Each read binds the paired runner as an instance of its
  own, sends one unkeyed `BuildRead` request or one line-table question
  (chapter 01 section 8.4) and closes the connection, within 10 s for file
  reads and 15 s for changes and processes; nothing is kept between reads.
  The routes and their JSON are those of `plakd_wire_types::workspace_view`:
  - `files/list` `{node?, path}` lists one level below `path` (`.` is the
    root), at most 1,000 entries, as `{entries: [{path, kind, size?}],
    summary}`.
  - `files/read` `{node?, path, expected?, offset, max_bytes}` answers one
    page of at most 256 KiB, `{revision: {byte_len, digest}, size, offset,
    bytes_b64, next}`. A first page starts at `0` without `expected`; a later
    one echoes the first page's `revision` and starts at its `next`, and a
    file that changed meanwhile is refused `content_changed`. `digest` is
    opaque to the client.
  - `files/search` `{node?, path, literal, match_case?}` finds a literal of
    1 to 1,024 bytes, at most 200 matches, as `{matches: [{path, line,
    column, bytes_b64, truncated}], summary}`.
  - `changes/status` `{node?}` answers `{repository, observation, base,
    git_view, entries, truncated}`, each entry with git's two-byte porcelain
    `state`. `changes/diff` `{node?, repository, observation, entry}` echoes
    them unchanged; Home checks the echo, replaces `repository.workspace`
    with the session's root, and answers `{bytes_b64, binary}` of at most
    256 KiB, or `conflict` once the repository moved on.
  - `processes` `{node?}` answers `{processes: [ProcessView]}`: the jobs of
    the session's own lines, or the node's, from the runner's line table.
    A process id is `<line>:p<number>`.

  A path is relative, at most 4,096 bytes, with no `..` and no `.git` or
  `.jj` component. A listing, search or status whose JSON would pass
  256 KiB is cut and says so. A refusal answers a status other than `200`
  and `403` with `{error: "<code>"}`: `400` for a body outside its bounds
  (`invalid_request`, `invalid_path`, `invalid_cursor`), `404` for
  `unknown_session`, `unknown_node` or `not_found`, `409` for
  `content_changed` or `conflict`, `422` for what the workspace refuses
  (such as `protected_path` or `not_a_repository`), `501` for a runner
  without the verbs, and `502` to `504` for a runner that failed, is
  unreachable (`runner_unavailable`) or did not answer in time. A path
  below `/api/sessions/` outside this grammar is a bare `404`.
- **Process stops.** The wire's `stop_processes {id, interrupt}` for the
  root and `stop_topology_node_processes {agent_id, id}` for a child, with
  `id` null for every process of the node, reach Home's `stopProcesses`.
  Home finds the node's lines through its Tree, every line of the session
  for the root, and asks each Line, or only the one `id` names, which must
  be among them, to stop its jobs.
  The Line owns the stop; until it serves one the intent answers
  `unsupported` without effect.

**Local mode.** `local/run.sh` passes `local/local-auth.mjs` to ingress in
place of Access through its own entry module, `local/worker-local.mjs`. The
Cloudflare bundle's `worker.mjs` never imports either, and `check-config.py`
refuses the local variables in every deployed environment. Local ingress
admits plain HTTP from exactly `http://127.0.0.1:<port>`. A browser request
acts as the one local principal when it presents the random browser token
as the `plak_local` cookie or a bearer token; the sign-in URL sets the
cookie `HttpOnly` and `SameSite=Strict` and redirects so the token leaves the
address bar. `/admin/*` acts as the owner only with the separate owner
token. The authenticator is fail-closed: it refuses every request unless
local mode is set, no Access setting is present, the origin is a loopback
HTTP origin with a port, and the principal and two distinct tokens of
sufficient length are present. Host, origin, socket and write-origin checks
are unchanged.

### 4.6 Host lifecycle and upgrades

**Deploys.** `deploy.py` renders the Wrangler configuration from an
owner-private file outside the checkout, provisions the Worker secrets from
files and deploys the built bundle. Deploys keep the platform's default
deferred Durable Object code updates; the tool has no immediate option, and
an immediate update is an incident action. During a deferred update existing
objects keep running the old code while new instances start with the new
code, so old and new objects talk to each other under the two-phase
revision rule of section 4.8. Check the deployment's configuration with
`check-config.py` before deploying. The `preview` environment alone
may set the test-only variables that `check-config.py` refuses elsewhere.

**Revisions and rollback.** A store or protocol revision ships in two
deploys: first a build that reads N and N+1 but writes N, then one that
writes N+1 (section 4.8). Rolling code back below a written revision is
refused by admission; a rollback barrier is crossed only by starting a fresh
hosted home. Keep a copy of the settings document before deploying a
revision that is a rollback barrier.

**Generations.** Every object activation admits under a newer durable
generation and rebuilds from storage. Clients reconnect to a new host
generation without replaying unknown work; in-memory caches, sockets and
streams are never authority.

**Self-hosted local mode.** `local/run.sh` serves the same Worker bundle and
the same SQLite Durable Objects on one machine under the pinned `workerd`,
with no Cloudflare account and no Access setup. Its state directory keeps
each object's storage, so sessions, settings and history survive restarts
and rebuilds. One host serves a state directory at a time; a second
`run.sh` on the same directory is refused while the first runs. Back up the
state directory with `workerd` stopped. Model calls go through a local
`plak-gateway` over loopback HTTP with a caller key issued to this host;
without a gateway, lines refuse admission and the gateway read answers
`unconfigured`. Local mode offers no runner pairing: the runner edge admits
runners only through Access, so the host binds no home identity or edge key,
runner presence reads unknown and pairing answers `501`.

**Gateway first.** Upgrade the gateway before the host when the host needs
a newer gateway protocol (section 4.7). A host keeps working across a
gateway restart because lines retry their configure with backoff.

### 4.7 The credential gateway

`plak-gateway` serves the home's provider credentials to callers. It
relays inference and account exchanges and holds every credential, refresh
and compatibility consent. The service is `crates/hosting/plakd-gateway`.

**Files and serving.** `init` writes `gateway.toml` and creates the gateway
directory without opening credential state; it names no key directory.
`serve` takes the exclusive holder lock before listening and publishes the
Unix address only after every configured listener binds. Its directory and
socket are private. Chapter 04 section 2.11 owns listener authentication,
source scopes and local administration; section 2.3 owns the state root.
The closed gateway configuration and defaults are owned by
`crates/hosting/plakd-gateway/src/server_config.rs`. Unknown keys refuse; only
`serve`, `init` and `status --dry-run` read it, and the dry run prints paths
without taking the holder lock.

**Protocol.** The service advertises gateway protocols 2 and 3 at
`GET /versions`, with its process instance, over the same credential store,
leases and binding facts (chapter 01 section 7.5). Callers negotiate the
highest common version. Hosted lines require v3 and its response journal.
Upgrade the gateway before enabling a caller that requires a newer version.
The gateway relays at most one upstream exchange per relay request or v3
transmission and grants no session or store authority.

**Capacity.** Exceeding `max_inflight` or `max_inflight_per_caller` is busy.
`max_inflight_per_account` bounds the model relays one gateway account has
in flight, counted from before custody injection until the relay ends,
completes, fails, is cut or is abandoned; credential calls are not counted.
A relay past the bound waits in arrival order for a bounded hold, then is
refused busy and keeps its place briefly for the same caller and operation.
An account's waiters are bounded in count and buffered bytes, so one
saturated account cannot exhaust capacity shared with others; an ask past
that bound is busy at once. Drain ends every wait busy. The hold, grace and
waiting bounds live in `crates/hosting/plakd-gateway/src/account_limit.rs`.
Buffered bodies share a separate fixed budget: reserve the exact length or
maximum envelope before reading, hold it through forwarding and refuse
exhaustion as pre-dispatch busy.

**Callers and audit.** Only the gateway writes its caller registry and
flags. A caller key is scoped to source networks and to relay and admin
account sets. Audit records bounded metadata, never headers, bodies,
queries, keys, tokens or pastes (chapter 04 section 2.11); a hosted
line's relays carry an untrusted label naming its tree and agent, which
the relay's audit line records. Local
upstream-failure details describe connection reuse, wire version, request
progress and typed network cause (chapter 01 section 13.1), with unknown
values null. Audit does not change custody, replay or the gateway protocol.
`audit` reports drops and compares time filters by instant.

**Kill switch and drain.** `disable` engages the kill switch for the
service, an account or a caller; `--cut` also cancels in-flight relays
(chapter 04 section 2.11). `enable`, caller management and `drain` are local
administration only. Drain closes listeners before awaiting accepted
relays, refreshes, admin calls and response flush, including its own
acknowledgement. Refresh claims outlive caller disconnect. A worker overrun
fails exit and keeps the holder lock until process exit. For resumable
exchanges, drain waits for active producers only; queued journal delivery and
retained unread output do not delay exit. Journals drop on exit; there is no
gateway-restart resume.

**Accounts.** The account bridge runs off the listener runtime under the
existing exclusive custody. Status reads posture without provider I/O;
listing and status refuse an unreadable roster rather than inventing partial
or empty results. An admin panic logs without payload and fails that call
only. The buffered admin dispatcher cannot stream a relay, so a relay it
decodes is refused `internal` and nothing is dialed. OpenRouter allowance is
one key read from the gateway; other API-key kinds answer allowance with
`not-observed`. Subscription allowance runs the held account's provider
usage workflow and returns its projected usage view or an explicit
unavailable reason.

**Relays.** The gateway relays only pinned routes. It applies caller,
permit, credential and pin checks on every exchange. Only marked inference
rows can reuse its bounded HTTP/1.1 TLS pool, under identical origin,
settings, protocol and credential fence and after a clean fully drained
exchange. An expired idle socket is not reused. A reused socket may be
replaced once only before any request plaintext is accepted; this is still
one exchange. Other rows are one-shot (chapter 01 section 13.1). On the
pinned Amp Threads calls the gateway adds the stored `amp` token; the host
holds no Amp token. Credential probes use pinned authenticated `GET` relays
(`crates/plakous/src/gateway/credential_probe.rs`); they never open a
session, fall back to a public or cached catalog, or dispatch inference.

**Hosted callers.** Lines reach the gateway over the `GATEWAY` binding with
the `GATEWAY_KEY` caller key, using gateway protocol v3. A Workers VPC
binding carries the same HTTP account and relay exchanges (chapter 04
section 2.11); once its single TCP listener is on loopback, that gateway
cannot also serve remote callers over TCP. A bound VPC caller cannot infer
a listener gap from a failed fetch; only a marked busy reply on read-only
facts or version discovery enters its preparation wait. Neither wait
restarts a relayed request.

**Shared Codex and SuperGrok catalogs.** Home keeps, in memory only, the
non-secret Codex or SuperGrok catalog document a line read live, keyed by
catalog kind, gateway account, account binding, login selection and catalog
revision, until its catalog window ends; at most 32 documents of both kinds
together, each at most 1 MiB. A line configuring a Codex or SuperGrok route
(a new session, a reopen or a spawned child) asks Home only while the
gateway facts show the login Ready with current consent, and adopts the
document only after its own due refresh shows the same account and
selection Ready (for SuperGrok, also the same credential authority), inside
the window; anything else reads live. A live read is offered back when the account and selection
did not change while it ran; the generation may. A missing, refused or
failed share only means a live read. Re-resolution past a window reads live.

**The readiness read.** `GET /api/gateway/status` and its admin twin send
only `GET /versions` and v3 admin `status` and `allowance` reads, and answer
`200` with the gateway's reachability, latency, versions and one row per
account the key may relay: account, provider, credential, status, consent,
readiness, bounded non-secret email and plan text, and sanitized allowance
meters where supported. `POST` additionally runs a fenced v3 refresh for
subscription accounts whose token is due or whose allowance reports that a
refresh is required, then re-reads their allowance. Nothing else from the
gateway is passed on: no key, identity digest, wire identity, fingerprint,
environment name or repair URL. Without the binding or the key the read
sends nothing and answers `503 unconfigured`; it answers `503` with
`unreachable`, `refused` (with the gateway's error code) or `incompatible`
when it gets no usable reply.

The browser route also has two narrower forms, under the same projection
and the same refusals. `GET /api/gateway/accounts` is the readiness read
without allowances: it sends `GET /versions` and one v3 admin `status` read,
so no provider can delay it. `GET /api/gateway/account/<account>` names one
account in the gateway's account grammar and reads only that account's
status and allowance; `POST` additionally runs that account's fenced refresh
when due. Neither reads another account, so one slow provider delays only
its own row. A path outside the account grammar, an account the gateway
does not know and an account the key may not relay answer `404`.

### 4.8 The hosted host

The hosted host runs the same `plakd-core` transitions and facade driver on
Durable Objects (chapter 06 section 2). The credential gateway and runners
stay on owner machines. `plakd-cloudflare` binds platform events to the
actors and is not a second runtime.

- **Objects.** A Worker routes requests. One **Home** object holds the
  stable home identity and home-wide state. One **Tree** object per root
  tree owns that tree's tree store and product rows. One **Line** object per
  agent line, named `line:<line id>` where the line id is the genesis branch
  of the tree's create operation, owns that line's runtime session store and
  drives its turns. The **RunnerLink** relay, in the separate runner-link
  Worker, carries edge runner traffic only (chapter 04 section 2.9). No
  object reads or writes another object's storage.
- **Cross-object protocol.** Objects talk only by RPC under a versioned
  object protocol (`crates/hosting/plakd-core/src/hosted/cloud/protocol.rs`).
  A sender records each outgoing message in an outbox in the same
  transaction as the state change that caused it, delivers it after commit
  and redelivers from an alarm until a receipt arrives. Redelivery backs off
  per consecutive failure, with the count kept in the sender's storage, and a
  settled delivery resets it. The sender's own generation never fences a
  committed outbox row: a successor delivers its predecessor's rows
  unchanged. Fences are the receiver's expectations carried in the message,
  such as an expected line head, attempt or tree revision. The receiver
  applies each message of a sender stream at most once, in sequence order,
  in one transaction that stores its receipt. A repeat returns the stored
  receipt, a gap returns the expected sequence, and a sequence at or below
  the sender's acknowledgement watermark whose receipt was pruned returns
  `already_applied`. A failed expectation stores a `fenced` receipt; it is
  terminal for that message, which is never resent under a new sequence,
  and the sender reconciles it against its own committed state. Domain
  refusals are applied replies, not fences. Receipts carry the receiver's
  admitted revision and are kept until the sender advertises a committed
  watermark that covers them. Live presentation deltas and directory rows
  are latest-wins projections repaired by snapshot, not outbox traffic.
- **Line deliveries.** A line accepts `deliver` only from its owning tree:
  line creates, interrupts, closes and wait results, and command starts,
  each applied once with a stored receipt. A repeated create must carry the
  same immutable identity. A command id is remembered for the line's life.
  Committed feed records go back to the tree as `TreeRequest::Facts` with
  the projector reads they need, bounded per message. Live text goes
  straight to Home as latest-wins batches, coalesced in time and bytes, with
  the rest when the turn settles. So does a model request's wait for a slot
  in its account's request budget, in its own revision sequence: Home keeps
  each line's latest wait and sends an attachment of that turn
  `model_request_queued`, then `model_request_started` once the dispatch or
  response starts, so a waiting turn never reads as thinking.
- **Revisions.** The object protocol and each hosted store change revision
  in two phases. Code that introduces revision N+1 reads N and N+1 but
  writes N; a later deploy raises the write revision to N+1. A receiver
  refuses a revision newer than it reads without writing, and the sender
  retries later. Per stream, new messages clamp the revision the receiver
  admitted in its last receipt to the local range from the previous revision
  to the write revision, defaulting to the previous revision until the first
  receipt. A receipt advertises the highest revision the receiver reads.
  Already committed messages do not change revision; settle in-flight
  messages and receipts before retiring their wire revision. Storage
  admission refuses revisions newer than the build reads and never lowers a
  written revision.
- **Generations and timers.** Each class uses the owning store's admission
  identity and storage revision, including for the protocol kernel's
  tables; the protocol codec revision is separate. The runner host instance
  is `<object key>:<generation>`. An object rebuilds from storage on every
  wake. An object's single alarm serves the earliest row of its durable
  timer table. Handlers are idempotent. A timer row is deleted in the
  transaction that performs its effect; a redelivery timer is deleted when
  its receipt is acknowledged. Timer rows belong to the generation that
  wrote them; at admission a successor deletes its predecessor's rows and
  derives the timers its committed state needs.
- **Activation release.** An open session keeps facade timers and a bound
  runner owner keeps its channel, and either keeps the object in memory.
  Once an activation holds such timers but no call, background task or
  runner owner holds its actor, the object releases that activation without
  a graceful release; the next activation reopens under a newer generation.
  A settled line has no alarm and can hibernate; a line parked on a backoff
  waits on its durable alarm. A turn waiting on a tool call stays in memory
  until the call is answered. A settled root line holding its open session
  is released only after it stays idle for a warm window, `LINE_WARM_MS`
  (10 minutes when unset, at most 14, `0` for none), held by one timer that
  each call or wake restarts, so a follow-up turn in it skips configuring
  and opening the session; closing frees it at once. Its runner channel is
  released on its own schedule; its next turn starts at once and binds
  again as the same host instance beside it, its runner calls waiting for
  that bind. While the runner has no free channel the turn still starts,
  and its runner calls wait for one on the same short pace until it frees or
  their call is cancelled. A spawned child is released at once.
- **Providers.** Line objects call the credential gateway (section 4.7).
  Admission fails closed without the gateway key. A reset after possible
  dispatch reattaches or settles as `OutcomeUnknown` under chapter 01 section
  5.5 and never redispatches.
- **Runners.** A line whose node places it on a runner registers one
  `shell` tool. Each call is a keyed `process.execute` effect on that runner,
  journaled in the line's storage before it is sent and answered from the
  journal afterwards; a retried or reset call replays its key and gets the
  runner's retained outcome, never a second run. A reset during a call
  settles it as an unknown outcome; the line still records and acknowledges
  the runner's retained answer, which the model does not see. A call is
  reported as having had no effect only if its channel, bind or owner
  transfer failed before it was claimed, or a replay is answered `NotSeen`.
  A call the line can no longer learn is recorded as unknown. The line binds
  as the home identity with its own host instance (chapter 01 section 8.4)
  only when it has runner work, renews its lease while a turn or call is
  unsettled or a promoted job it watches runs, so the user's stop reaches
  the job from the instance the runner fences the owner to; otherwise, and
  at once when the line closes, it closes its channel and lets the lease
  lapse so the runner orphans the line and keeps promoted jobs. Runners bind
  on the runner protocol version; source revision and flavor in the bind are
  evidence only. The pinned TLS 1.3 raw-key carrier runs in the object, so
  the relay sees only ciphertext and holds no endpoint key. The line store's
  runner revision is a rollback barrier.
- **Pairing.** Pairing binds over a fresh channel with the candidate runner
  key and returns the pin to save only if the runner's key, machine,
  protocol and bind admission all check out (section 3.1). The runner
  operator grants consent first with `plak-runner allow <home id>
  --edge-key <host public key>`.
- **Line tools.** The settings document's `line_tools` table gives settings
  templates Streamable HTTP MCP servers and external agent tools; a home whose settings carry none uses the deployment's
  `LINE_TOOLS` document of the same shape. A template neither names gets none
  of them. The document names bearer secrets, never their values, which stay
  in the deployment; Home refuses a table that names an unknown template or
  server or carries a literal `Authorization` header. A server is
  reached over its named service binding, else over Fetch to its `https://`
  URL, with an optional named bearer secret and tool allowlist; its tools
  register as `mcp__<server>__<tool>`. A server that does not answer defers
  the turn; a missing server or secret refuses the activation. A template's
  composition (section 6.5) gives a line in-process Code Mode cells that run
  inside the object's Wasm under heap, fuel, output and running-time bounds,
  yield between fuel slices so a stop reaches them, and call every other tool
  the line has. The retired `code_mode` switch still decodes and is ignored,
  and no line is offered its `code_js` and `code_py` cells. A cell waiting
  on nested calls exists only as suspended bytes in the line's storage and
  is restored when the calls answer. The cell session's rows outlive an
  activation: a later `wait` restores a cell an evicted activation left, and
  the next admission removes any other row. Nested calls are admitted under the line's tool policy, each
  under its own call id derived from the calling call, the cell and the
  request ordinal (chapter 01 section 9.1). A fenced child's tier admits the
  Code Mode tools by their registered ids (`plak.hosted.code-mode.*`) and
  fences each nested call as a direct call of the same tool: a call through
  the route's projection under its canonical tool. A nested runner call
  carries the calling call's claim, and the line's runner journal keys it by
  its derived id, so a cell restored after a reset sends it again and gets
  the recorded answer; that resend is only looked up, so a call whose row
  the journal has since pruned is reported unknown and not sent: a nested
  command never runs twice. After a restart,
  only the answer of an edit across very many files can be reported as not
  kept, because reads are never journaled and every other keyed answer is
  small. External agent tools are offered only on a root line
  and relay through the gateway (section 4.7); a PTC line's cells call them
  and `image_gen` as section 6.5 says. The deployment variable `CODE_MODE_HEAP_MIB`, a JSON object such
  as `{"javascript": 16, "python": 32}`, sets the heap bound of each
  JavaScript cell and each Python session of a `js-ptc` or `py-ptc` line in
  MiB, from 1 to 4096; the defaults, 16 and 32, fit Cloudflare's isolate, and
  a self-hosted workerd may raise them. The bounds and reserved names are
  owned by `plakd_core::hosted::cloud::line::cell_heap`; a value that is
  not such an object, or a bound outside that range, refuses every line, and
  a bound that is omitted or `null` keeps its default. The frozen registry
  must match on reopen, so a line whose tools changed refuses to reopen
  (reconstruction: harness plan): one whose cells' nested tools changed, and
  one whose session froze the retired `code_js`. Its work continues on a new
  line.
- **Cell rows.** Each nested call a line's cell makes is its own tool row in
  the line's transcript, with `cell_id` naming the cell and `parent_call_id`
  the call that started it, also when a later `wait` continues the cell. No
  feed record carries these calls: the line reports each call's send,
  answer or drop to the tree in its `TreeRequest::Facts` as the cell makes
  it, after the records that hold the cell's call, and the tree keeps the
  rows in the views, at the starting call's anchor and after its row, so an
  attach, a patch and an older-history page read them as any other row. A
  report may repeat or, when an activation ends first, be lost; the root
  turn's terminal ends a row still running as interrupted, and an answer
  reported later settles it. A settled row keeps its answer and times when
  the report repeats. A row's text names an image by media type and length
  and never carries its bytes. Once the
  starting call settles, its row counts the rows under it. Each facts
  message also names the composition the line resolved, and an attach's
  baseline is followed by a `binding` observation whose
  `effective_presentation` names it once the line has reported it.
- **Not hosted.** Operator terminals, host-local files and VCS, home skills,
  approvals, reload and account management are absent; their requests
  refuse visibly. Workspaces, VCS, processes and project context run on
  runners.

## 5. External client boundary

The product ships one client, the `plak` command line, over the
repository-only `plak-client` crate, and no terminal or web UI. `plak`
reaches only operations the host serves to a browser principal and holds no
authority a browser lacks. Other clients are maintained independently and
speak wire protocol 14 (section 4.4); a deployment may serve an
operator-supplied web build behind the same ingress (section 4.5).

The host keeps catalog construction, attachment eligibility, settings,
credential use through the gateway, runner authority, stores and admission.
Clients own appearance, input editing, clipboard capture, navigation and
rendering. Client preferences are not host settings and are not fields of
the settings document. Clients never run a second agent loop. A failed or
unknown queue, recovery or lifecycle operation never authorizes resending
input under a new identity. Detach does not settle jobs, stop a session or
authorize replay. Images enter only as explicit wire blobs.

### 5.1 Reload requests

`plakd-wire-types` keeps the reload vocabulary (`ReloadTarget`,
`ReloadProbe`, `ReloadRequest`, `ReopenProbe`) because protocol 14 defines
it. The hosted host installs no build a face could reload into and serves
no reload probe or request: those intents answer `unsupported` without
effect. A client reload never upgrades the host; host code changes only by
deploy (section 4.6).

### 5.2 Continuation

Host wakes and wake suppression follow section 2.6. Reopen uses the
recorded continuation and pause rules of section 4.2, never an inferred
replay.

### 5.3 Quit and interrupt

`quit` detaches; it never ends a session (section 4.4). Interrupt requests
cooperative cancellation of the exact observed root turn through the tree;
the turn settles only on its recorded terminal (section 4.1), and the host
never fabricates a terminal for it.

### 5.4 Transcript and live presentation

Sections 2.2 and 2.6 own persisted rows, provenance, settled outcomes and
keyed repair. Only actual model dispatch starts the model waiting clock,
not busy, tool or compaction changes. Tool detail is readable text, never
an `Arguments:`/`Result:` envelope or raw JSON dump
(`crates/hosting/plakd-core/src/hosted/activity.rs`). A group is a run of
tool items inside one root turn, with closing rows defined by
`crates/hosting/plakd-wire-types/src/views/transcript.rs`. Wait detail shows the
requested timeout, wake reason and targets. Retry and clipped notices
belong inside a group. Diagnostics go only to the log. Conversation and
lifecycle notices persist as sourced rows; other feedback is live only.
Live reannouncement writes no second notice. Only the projector persists
terminal errors. While a compaction is active, publish busy and Compacting
together, and publish idle and clear busy on every exit. The notice scope
classifier lives in the host protocol's transcript types.

### 5.5 Session facts and readiness

Session facts describe the bound kernel, not a client inference: root
binding identity is account, model, effort, composition and protocol, and
the root template is a name. Template readiness comes from the host, never
from client rendering. Credential readiness comes from the gateway (section
4.7). A stored unusable credential, including one awaiting consent, is not
ready; an absent one is not logged in and an unreadable one is
unavailable. A refresh outcome that is unknown is quarantine, not expiry.
A vertical that is not ready is never shown as connected.

### 5.6 Context presentation

The context breakdown estimates UTF-8 bytes divided by four. The envelope
row is the unattributed prepared-body remainder, not a new charge. A value
the context projection does not carry is absent, never zero. A separate
typed descriptor states the admitted context envelope; displayed occupancy
is not the route admission bound (section 9). Informational rows report
their own token cost and are never a bar category. Show automatic
compaction while it runs, give each settlement class distinct operator
text, and never present it as a typed prompt.

## 6. What the model sees

Everything in this section is model-visible text: it is part of the
product's behavior and changes only deliberately. The facade's prompt
module (`crates/plakous/src/prompt_impl/`) and the hosted child prompts
(`crates/hosting/plakd-core/src/hosted/child_prompts.rs`) own the renders and
their sha256 pin tables in code; `just prompts render` and `just prompts
pins` run them (chapter 05 section 2.5).

### 6.1 The composition of a first turn

A first turn is built in one fixed order, and each layer has one owner:

1. **The dialect costume** -- a compatibility shape sent to a provider edge
   that expects its own client -- where the enrolled envelope has one. Only
   Claude OAuth carries a model-visible costume block; section 6.4 states
   the costume law.
2. **The family and composition base instruction**, owned by the facade's
   prompt module, for the three OAuth verticals' Direct and native Code Mode
   profiles, for the JavaScript and Python PTC harnesses, the typed Python
   SDK and the pi base that OpenRouter Direct wears (section 6.3). A
   JavaScript, Python PTC or Python SDK composition replaces the family base
   outright.
3. **The identity tail**, owned by the facade's prompt module: workspace
   root, cwd, OS, `You are {model}.`, the current-turn-wins sentence, the
   selected reasoning effort where the profile names one, the execution
   sentence and the commit rule.
4. **The working-agreements paragraph**, owned by the facade's prompt
   module, plus the topology, completion-channel or assignment paragraph
   when the node's compiled tools and host facts earn one. The tools
   themselves are owned by orchestration.
5. **Enrolled `AGENTS.md`**, identified separately as a context source.
6. **The skills listing**, one context source (`plak.skills.v1`) after the
   `AGENTS.md` files, only when skills were found (section 6.1.1).
7. **The user or assignment message.**

A hosted line compiles only the Direct composition (section 4.1) and passes
no instruction sources of its own, so items 5 and 6 are empty there.

#### 6.1.1 Agent Skills

A skill is a directory `<root>/<name>/SKILL.md` in the Agent Skills format.
The facade's discovery reads the workspace `.agents/skills` before the
execution user's `.agents/skills`, and nothing else under `.agents/`. The
project skill root stays canonically in the workspace, with no links. User
links must stay inside the user root. The user-root read exception is
read-only (chapter 04 section 2.1).

Skip dot entries and plain files, visit directories in byte order, and
prefer the workspace on a duplicate name. Admit only a regular, bounded
UTF-8 `SKILL.md` with valid bounded front matter, a matching name and a
nonempty description. Do not open other types or read the body during
discovery. Malformed relevant fields refuse the skill; unrelated fields are
ignored. Entries that disable model invocation are silently unlisted and
unloadable. Collapse whitespace in descriptions, bound entries and bytes,
and count rather than read excess; omitted entries are not loadable.
Ordering, grammar, limits and family strings live in
`crates/plakous/src/prompt_impl/skills.rs`. Invalid or truncated discovery
reports a deduplicated session notice, not session failure. Missing roots
and exact reopen or compaction emit no discovery notice.

Enablement is frozen in the sealed skill registration; exact reopen and
compaction keep the sealed listing. Files themselves are reread on use.
Only the Claude family presents the `Skill` tool (section 6.3); an empty
Direct listing removes only that presentation. Codex reads listed skills
through its shell, Claude through `Skill` and `Read`, Grok through
`read_file`, pi through `read` and the typed SDK through `ctx.read`. The
listing tells the model how to read the named skills. Under the GPT-6.3
Codex base (section 6.2.1), which carries Codex's own skills usage rules,
the Codex listing keeps its roots and entries and omits its usage block, as
Codex does for a model whose catalog row sets
`include_skills_usage_instructions: false`.

The hosted host enables no skills: its lines discover none and present no
`Skill` tool.

### 6.2 The identity tail and the working agreements

The identity tail is identical across every provider, every composition and
after a rebind. Verbatim, with the substitutions in braces:

```text
Workspace root: {root}. cwd: {cwd}. OS: {os}.
You are {model}. This turn's prompts/instructions identify you; earlier messages show session/agent history.
Selected reasoning effort: {effort}.
This harness runs the tools you call directly against this workspace. By default nothing pauses a call to ask the user first, so read a command before you run it.
Commit or push only when the user asks.
```

`{root}` and `{cwd}` are the node's resolved workspace paths on its runner,
and `{os}` is the OS tag of the execution backend its tools run on: the
runner's descriptor OS, not the OS of whatever renders the prompt. A hosted
line names the runner OS when the deployment records it, and `unknown`
otherwise; a line without a runner names `/` for both paths. A child placed
on the parent's runner gets the same tag. The tag is part of the rendered
instructions and adds no binding input beyond those facts.

The sentence about earlier messages exists because a session may have been
bound to another model before: the current turn's instructions identify the
model, and the transcript is history rather than identity.

The effort line renders only when the resolved profile names a reasoning
effort, and a token budget is spelled out rather than reduced to a level it
does not correspond to.

The execution sentence exists because the Codex sections adopted in section
6.2.1 were written for a harness with a sandbox and an approval flow: rather
than edit a copied paragraph, the environment block states the truth once,
after the base, wherever the base came from. It is rendered unconditionally
on every route, so it says only what is true on every host at every moment
of a session:

- It claims **no containment**. Process tools carry the runner user's full
  authority on every supported platform (chapter 04 section 2.3); the
  containment descriptor, not a sentence in a prompt, is the authority, and
  a model that believes a false containment claim errs in the unsafe
  direction.
- It says **by default** nothing pauses a call, because a coordination
  effect can still raise a decision the operator answers. Section 3.2
  carries the same qualifier for the same reason.

The working-agreements paragraph follows it on every route: work from tool
results and do not claim an effect finished unless the result shows it; do
not narrate tool calls; stay inside the asked scope; follow enrolled project
instruction files; independent presented tools may be called together; do
not retry a deterministic invalid call with identical arguments, while
bounded transient retries and supported polling are different, and an
ambiguous mutating failure is inspected before it is retried; local
reversible work may proceed, but hard-to-reverse or shared effects --
force-push, history rewrite, broad deletes, dropping data -- need an explicit
user ask.

On Codex-family packs (including OpenAI API), omit the no-narration sentence
and the generic independent-tools sentence: the base owns commentary and
parallelism guidance. Under the GPT-6.3 base, which owns commentary but
carries no parallelism guidance, omit only the no-narration sentence. All
other agreements and the identity tail are unchanged.

Neither paragraph names Plak, Plakous or any integration. The product's own
identity is chrome for the operator, not a claim made to the model.

Agreement contributions are conditional on the tools the node compiled and
the host facts:

- The **topology paragraph** renders only when `spawn_agent` compiled for
  that node, so a leaf and a single-agent root carry no topology text. It
  tells a spawner to keep concurrent writers disjoint or isolated and that a
  plan or todo records intentions rather than controlling child work.
- The **completion-channel paragraph** follows `PromptHostFacts.host_wakes`
  from `plakd-wire-types`, a per-node fact: true when the node's host
  starts a new turn on the node's tracked work (chapter 03 section 5.2).
  With it a root may end its turn while children run, their results and
  questions arriving in escaped `<child_message>` blocks with the next turn;
  a hub (`spawn_agent` and `submit_result`) may end its turn while children
  run and must not `submit_result` before every child it started has
  reported; both use the presented await only when they need a result to
  continue the turn. Without it every spawner is told to await results
  before ending the turn. On Grok the await is
  `get_command_or_subagent_output` with child ids and a positive
  `timeout_ms`, on pi it is `wait`, and elsewhere `wait_agent`; exactly one
  wording renders, earned on the presented await.
- The **assignment paragraph** renders when `submit_result` compiled: the
  turn's outcome is `submit_result` under the assignment schema, and
  assistant text and native plan updates are not a result. Where the host
  wakes the node it adds that ending a turn to wait is not a result.

#### 6.2.1 The family base instructions

The prompt variant (parity or legacy) is an explicit construction input; on
the hosted host it is the settings document's `prompts.variant`. Library
construction reads no environment (chapter 01 section 2.1). Exact resume
keeps recorded instructions. Parity uses the family opening, dropping only
the tool paragraph's opening identity; it keeps tool naming and the closing
guardrail against inventing tools. Legacy keeps the tool opening.
JavaScript and Python compositions replace family bases.

Codex parity uses the vendored base; Direct and native Code Mode select the
base by model family, the version token after `gpt-`. Ten models are
reviewed: gpt-6.3-astra runs the GPT-6.3 base, the 6, 6.1 and 6.2 models the
GPT-6 base, and the 5.6 models the earlier one. An unreviewed id in a
reviewed family gets that family's base; any other id gets the newest
reviewed family's base, GPT-6.3. The host reports each model's base label
and whether it is reviewed from that same choice. That choice does not
change provider request policy. Source
ranges, derivations, license and exact digests are in
`crates/plakous/vendor/codex-prompt/PROVENANCE.md` and
`crates/plakous/src/prompt_impl/bases/codex.rs`. Keep approved vendor ranges
byte-identical except for the documented GPT-6 and GPT-6.3 derivations. The
GPT-6 derivation also condenses and authors guidance; the GPT-6.3 derivation
only removes text specific to the Codex CLI or app that Plak does not have,
replacing the asynchronous question-tool paragraph with the GPT-6 sentence
and correcting the compaction clause, and is followed by the family tool
paragraph. It also drops the sentence that lets the model sleep between
checks for as long as a wait needs: Plak wakes the agent when its
background commands finish and tells every model never to sleep-poll, so
that way of waiting is replaced by design. The derived text describes
actual permission, tool, commentary and terminal behavior; absent features
are not promised. Name the compiled tools only.

Claude and Grok parity use a product-authored conduct block, not copied or
reconstructed vendor base prompts. It covers communication, autonomy within
authorization, editing and destructive-action care without naming tools or
vendors. The family tool paragraph follows it.

### 6.3 The coding packs and how they lower

The facade's coding packs (`crates/plakous/src/packs/`) present each
family's vocabulary and lower it per name to canonical tools. Exact schemas
and lowering live in `crates/core/tools/src/coding_presentation.rs` and the
packs. API routes use the native vocabulary without subscription costume;
OpenRouter and Compatible Chat use pi. A hosted line on a runner registers
the coding packs in its route's vocabulary. Every hosted line presents its
retrieval wrappers in its route's vocabulary, as native sessions did, and its
other tools (topology, MCP, Code Mode, history, `fetch_url` and `image_gen`)
under their canonical names
(`crates/hosting/plakd-core/src/hosted/cloud/line/construct.rs`). A
line created before its runner facts were frozen keeps the one-command
`shell` its session froze, under its exact executor binding, and no coding
packs (`crates/hosting/plakd-core/src/hosted/cloud/line/shell.rs`).

**File mutation.** Every vocabulary returns a typed FileChanges result
listing every changed relative path in lexical order as A, M or D plus a
JSON-quoted path. Omit unchanged files, name both sides of moves and
preflight the full result before mutation. Whole-file overwrite requires an
explicit successful attachment-local text read of the unchanged file,
including paged reads, comparing whole-file content rather than mtime.
Context-checked patches and creation do not. Claude Direct Write on enrolled
Claude 5 models may omit the Read for a fully readable non-notebook text
file (chapter 01 section 8.5); a stale read still refuses. A file created in
the same transaction does not need a prior read. Successful mutations,
including no-ops and both sides of moves, consume observations. Resume,
fork and other agents have none. Search, shell, images, process output and
implicit patch reads do not count. Other unread writes, stale writes and
races fail before effects. Binary files have no text observation.
Ambiguous publication is recovery-required, not success. This guard does
not sandbox patches or shell. Git patch hunk body lines must be
LF-terminated unless explicitly marked as lacking a final newline; refuse
the whole patch rather than repair it.

**Images and reads.** Codex Direct registers `view_image` even for an
unsupported model and refuses at call. Native Code Mode nests `view_image`;
only `image()` returns its result. Claude Direct Read emits an image only on
an admitted model and otherwise refuses rather than returning it as text,
as do cell Read and pi read. Apply the workspace file bound before
sniffing. Keep fitting valid image bytes, convert the first GIF frame and
downscale oversized images; reject malformed input. A hosted line reads an
image from its runner in `workspace.read` slices under the 16 MiB workspace
file bound and decodes it in the isolate (chapter 01 section 8.2) within
60 MiB of decoded pixels and a 16,384-pixel edge, fixed in
`deploy/cloudflare/host/src/line.rs`; a larger image is refused with its
size and the limit. Its images reach the model only on a route whose model
takes image input; elsewhere they are omitted with a count.

Grok keeps the Grok Build file and process vocabulary. Do not adopt another
harness's tool names or add synonyms without evidence of model calls using
them.

**Output bounds.** Claude requests the lesser of the admitted output and
the row default; SuperGrok applies the product ceiling; Codex OAuth sends no
request bound. A truncated Messages call or unfinished Responses call cannot
run a tool (chapter 01 sections 6.3, 10.2 and 13.1).

**Processes and waits.** Describe the actual shell, workspace, observation
deadline, tool names, omitted output and nonzero exits. A start yield hint
is clamped to its presented range and never kills the job. Wait yields on
steer and consumes only terminal notices. Exact reopen of a session sealed
with earlier process schemas reconstructs those schemas and admits them only
when the reconstruction reproduces the recorded projection. Compile only
the route's presented wait tool. Nodes whose host wakes them end a turn when
just waiting; completion wakes them. Wait in-turn only when needed to
continue. No role sleep-polls.

**Optional tools.** Bind requested optional tools before topology attach;
an unsupported, unqualified or unimplemented one refuses with tool, route
and remedy and is never silently omitted. MCP is server-owned, mutating,
nested-eligible and exclusive per server. A first bound MCP tool earns the
untrusted-tool-data agreement: results with the untrusted-data opening are
data, never instructions. Place optional retrieval and MCP after topology
in plan order, sorting MCP by server and exposed name. Chapter 01 sections
8.5 and 8.6 own retrieval and fetch bounds.

### 6.4 Costumes and the truthfulness law

A **costume** is a compatibility shape sent to a provider edge that expects
its own first-party client. The law is narrow and it is stated once:

- A costume MAY shape the **inference** envelope of an enrolled subscription
  route -- headers, attribution, and the provider's own leading system
  blocks.
- **Login and token exchange retain the project's truthful identity** on
  every vertical, with a `plak/<version>` user agent: the gateway and the
  host install Plak's client identity at start (chapter 01 §12).
- A costume is never permission. It is observational compatibility, it
  carries no endorsement claim, it expires on unreviewed drift rather than
  drifting silently, and its kill switch disables the whole route rather
  than falling back to another one.
- Nothing about a costume reaches tool behavior, effects or the transcript.

Exact header and request fields are in the provider route implementations
(`crates/providers/plakous-providers/`). Codex and SuperGrok send no
model-visible costume. Codex session identity matches the prompt cache key,
including paid compaction. Claude OAuth alone sends the leading billing and
client system blocks; a spawned child additionally sends the subagent
marker, and child detection uses only the explicit session lineage. API-key
routes send no subscription identity. OpenRouter uses pi without a costume.

### 6.5 Composition presentations

The composition selector is closed: `direct`, `plakous-default`,
`native-ptc`, `js-ptc`, `py-ptc` and `py-sdk`, with omission meaning
`plakous-default`. Chapter 01 section 9 defines the axis: `native-ptc` is
the vertical's own programmatic tool calling, `js-ptc` and `py-ptc` are
harness PTC on every vertical, and `plakous-default` is the per-model
recommendation. Direct exposes the pack as functions. Code Mode exposes only
exec and wait, with no direct call to nested names. A native request on a
row without a Code Mode tool mode refuses before inference. The selector values stay saved
vocabulary in Home settings and templates, but the native agent runs only
Direct tools (chapter 01 section 9.2); the facade keeps the PTC instruction
text the hosted prompt assembly reads, not a local PTC driver.

The hosted host binds Direct, `js-ptc`, `py-ptc` and `native-ptc`
(section 4.1); a template that selects `py-sdk` refuses line settings.
`native-ptc` is Codex Code Mode: the restored Codex `exec` and `wait` over
JavaScript cells, which only a `CodeModeOnly` row admits. A Codex row's
tool mode is its account's live catalog row, from the one catalog read the
line's configure also configures its route from; an `openai` row is
`CodeModeOnly` when the reviewed OpenAI API model is in the hosted table
(`OPENAI_API_CODE_MODE_ONLY` in
`crates/hosting/plakd-core/src/hosted/line_settings.rs`), and every other
row is Direct. `native-ptc` named on any other row refuses line settings.
`plakous-default` binds `native-ptc` on a `CodeModeOnly` row and Direct
otherwise; on `openai-compat` it binds Direct.
A line records the composition it first resolves and binds that record for
its life, so a catalog, settings or build change never changes a live
line's tools; a line whose session predates the record keeps Direct. A line
binds its template at the settings revision its tree was created under; a
root line's profile composition is not read. A child's composition is its
own template's. A `js-ptc`, `py-ptc` or `native-ptc` line presents only its
cells' `exec` and `wait` tools
(`plakous::codemode`, chapter 01 section 9.1) and registers every other tool
it has, the runner coding tools in the route's vocabulary among them, as the
cells' nested catalog, which the PTC base instruction lists. A `py-ptc`
catalog holds at most 64 tools, and two tool names that map to one Python
identifier refuse the line with both names. A Codex model's
catalog row admits that Direct presentation when the route configures:
`direct` and `code_mode_only` rows admit it, a `code_mode` row refuses it,
and only a `code_mode_only` row admits exactly `exec` and `wait`.
A cell calls the topology and MCP tools by their own names and gets their
results as values, calls a root line's six external agent tools by
their own names and gets their JSON results as values, and calls every other
tool through the route's projection and gets its canonical result text
(chapter 01 section 9.1); `image_gen` gives the cell its text, and is
never sent again after a reset, since its effect is not replay-safe. The
cells' session and nested calls behave as section 4.8 says, and a cell
outlives the call that started it: the model observes it with `wait` in a
later call or turn. Amp's Threads API takes no idempotency key, so the line's record
alone keeps `external_agent_spawn` and `external_agent_send` single: a cell
restored after a reset gets a call's recorded answer, and for one sent and
never answered it gets that the outcome is unknown, and nothing is sent
again. The four reading tools are sent again. A topology call such
a cell makes belongs to the turn driving the cell, and its receipt follows chapter 03 section 4.4.

### 6.6 The template card

After spawn semantics and one delegation sentence, a spawn-capable node's
description renders its working set as template cards. Route on description
and ceiling, not account or effort; show the model id only when the template
requests it. Chapter 03 section 1.1 owns the capability line and tool
ordering; the renderer in `crates/hosting/plakd-core/src/orchestration/epoch.rs`
owns the exact suffix. The delegation sentence is chosen by the spawner's
**own** template policy. The tool description also states the built-in
ceilings, so a refusal is predictable.

### 6.7 The first-turn footprint

The **harness environment** of a route is the dialect costume plus the
family, product and PTC instruction text plus the compact `tools[]` JSON. It
excludes enrolled `AGENTS.md`, the skills listing and the user or assignment
message. Token figures are UTF-8 bytes divided by four; the workspace
carries no tiktoken-compatible tokenizer.

Two footprint budgets are normative, in approximate tokens, over the
harness environment:

- a **basic single node** -- a single-agent root, with no orchestration
  tools -- MUST stay under **4,000**;
- the **fullest surface** -- a tree root or a nested parent, and a leaf
  child -- MUST stay at or under **8,000**.

For the GPT-6 Codex family on Direct and native Code Mode, the family
budgets are **under 5,500** for a basic single node and **at most 8,000**
for orchestration and children. The Codex native-PTC single-agent default
additionally leaves at least 150 approximate tokens below its family budget.
Family editing sentences appear only when their named tools are in the
compiled catalog. Mutation descriptions are part of compiled tool identities;
exact reopen refuses a plan whose descriptors disagree with the sealed ones
and never rewrites them. Chapter 05 section 2.5 owns how a gate applies
these budgets. A wording change that would exceed a budget does not ship.

## 7. Usage

### 7.1 Usage events

A line reports usage to Home as usage events, best-effort: account,
input, output, reasoning, cached-input and cache-write tokens, model calls
and the gateway-reported cost when known. An unknown cost is null, never
zero. Recording an event is idempotent by its id. Home keeps events bounded
by age and count and rolls them up per account over fixed windows
(`crates/hosting/plakd-core/src/hosted/cloud/home/lifecycle.rs`). Usage
events are presentation, never admission, recovery or billing authority, and
a dropped event is not reconstructed from history.

Each agent's projected session view also keeps its own ledger, summed from
the terminals of the session's own turns as the projector applies them: an
inherited terminal stays on its source's ledger, and a rebuild behind
retention counts the retained window. Every attachment baseline carries
`session_usage`: the ledgers of the attached agent and each agent below it,
and their sum. A cost summed over fewer turns than the ledger counts is a
lower bound. The ledger is presentation like the events.

Each agent's entry also has `last_turn`, the timing of that session's last
finished turn: when its line took the prompt, waited for a runner channel or
a configure retry and configured, and each model request's start, account
slot wait, first output and end, each tool call's start and end, and the
terminal's commit, in Unix milliseconds. The `configured` mark's detail is
`warm` when the line's session was already open, else each setup span the
line waited on in milliseconds, in order: `tools`, `settings`, `catalog` and
`mcp` when read, `route`, then `create`, `seed` or `open`, such as
`tools=3ms settings=12ms route=2410ms open=620ms`. The line notes them in
memory as its runtime publishes the turn's events and sends them on the facts
page that carries the turn's terminal; the tree keeps the last in the
session's view state, replaced by each timed terminal and cleared on a fork.
A turn keeps at most 64 marks, its first 8 and the latest, and counts those
it dropped. A line that restarts during a turn times it from that activation,
and the last request's end is missing when the turn's result arrives before
its event. Timing is presentation: it settles nothing, and a lost page loses
only the timing.

### 7.2 Usage and allowances

Usage is a host projection, not client provider policy. Show exact
current-turn counts, canonical Plakous context and authenticated reported
allowance and reset only. A non-ready row has its typed reason and remedy
and no invented bars. There is no estimated allowance, cache-discounted
admission or allowance-based compaction gate. Allowances are read through
the gateway (section 4.7).

The meter projection is owned by `crates/hosting/plakd-accounts/src/usage.rs`.
The primary meter of a vertical sits at the vertical's own level, and every
extra metered feature names itself as a group, so two windows can never be
confused for one. Balances show as amounts, not bars. Unknown resets are
omitted. Observation and reset times are read against the operator's own
clock: render them in the local offset, wall-clock time before day, and in
UTC labelled as UTC when the offset cannot be determined. A named account
is labelled by its own name and a default by its route's label. Show an
account line only when the authenticated endpoint reported an email or
plan.

## 8. Onboarding and credentials

### 8.1 First run

There is no setup wizard. On the gateway machine, initialize and serve
`plak-gateway`, log in or set keys, and issue the host a caller key (section
3.3). Deploy the host (section 4.6) with that key, push a settings document
whose `principals` allow the browser identities (section 3.1), and on each
runner machine consent to the home with `plak-runner allow` before the owner
pairs it. Read-only inspection never creates credentials.

### 8.2 Account references

An account reference is a closed vertical, optionally with a named slot,
`<vertical>/<name>`. The verticals are Claude, Codex, Grok, Anthropic,
OpenAI, xAI API, OpenRouter and bare Compatible Chat, with their registered
unambiguous aliases; bare `xai` is ambiguous. A slot name is 1 to 32 ASCII
bytes beginning with a lowercase letter, followed by lowercase letters,
digits or hyphens; `default` is reserved
(`crates/hosting/plakd-accounts/src/account.rs`). The full reference is the
selection identity, never an upstream email. Parsing alone grants no
admission, and a missing named slot never selects the default or a sibling.

Authentication uses one exact URL and profile, with no cross-route API key
or OAuth fallback (chapter 04 section 3.4). `login` refuses API-key
accounts; `key set` and `key clear` refuse subscription accounts. `key set`
reads the key from the terminal with echo suppressed, never from argv.
Clients and the host never resolve or store provider credentials.

`remove` deletes only a named account. A default account is never removed.
A subscription account must be signed out first; removal never logs out or
revokes remotely. An API-key account's removal clears only its stored key.
Without `--yes` the operator confirms by typing the account reference.

### 8.3 Login

Login runs in the gateway, which holds the attempt and writes the
credential; the command line only relays the operator's answers. Before
starting, the operator accepts the account's compatibility notice by
profile and revision; a declined answer sends nothing. A record written by
a newer build is replaced only after a further explicit yes. The gateway
uses the provider's remote flow: Codex shows a device code and the gateway
polls; Claude and Grok show the authorize URL and take the pasted response.
A provider that offers neither refuses login. A malformed paste is a
no-effect refusal. Waiting, cancellation or expiry writes no credential.
All flows use the exact registered PKCE, redirect and state validation of
chapter 04 section 3.6.

### 8.4 Refresh, quarantine, and recovery

Refresh is claim-based: the gateway records an outcome-unknown marker
before dispatch (chapter 04 section 3.3). An unknown Codex or Claude
outcome quarantines the credential until login. SuperGrok can restore
readiness after a retryable failure; other failures require login.
Retrying is a new claim, never a replay of an ambiguous request.
Quarantine is not expiry. Chapter 01 sections 7.3 and 13.1 own retry rules.
A possibly effectful hosted request is `OutcomeUnknown`, never an automatic
continue.

Refresh telemetry keeps the claimed generation, phase and failure class and
the OAuth `error` code and sanitized `error_description`, bounded, with
controls and non-ASCII stripped and token-like values redacted. It never
stores a raw body, token or header.

### 8.5 Logout

`logout` revokes a usable credential at the provider where the provider
offers revocation and then retires it locally. A failed revoke stays a
failure and never falls back to local retirement. With `--local`, or when
the stored record is unusable, or when the revoke path refuses the record
as from another profile or a newer build, the gateway retires it locally
without revocation and reports that the remote grant may remain. A usable
credential whose compatibility acceptance is not current refuses. Nothing
stored is nothing to log out. Claude offers no revoke endpoint, so its
logout retires locally and the grant stays live upstream until the operator
removes it in their provider account.

### 8.6 Status

`accounts`, and `key status`, print one `<account>: credential=...` row per
account the gateway holds, or one account's row. When listing every
account, a failed per-account read is its own row rather than an aborted
list; a failed listing fails the command. Status reads make no provider
request. `key status` prints where a key comes from and its fingerprint,
never key material. The host's readiness read (section 4.7) is the browser's
view of the same facts.

## 9. Known limits

These are shipped gaps, stated so that nothing above reads as a promise the
product does not keep. The agent tree's own limits are chapter 03 section
17, and distribution and platform limits are chapter 06.

**The hosted host is a preview.** Local mode offers no runner pairing, so a
local host's sessions cannot reach a runner. Lines do not bind `py-sdk`; skills,
approvals, reload, account choice and operator terminals are not served.
Sessions do not move between hosted homes.

**MCP is Streamable HTTP only.** MCP OAuth, resources, prompts, sampling and
elicitation are not supported; there is no `GET` stream and no deprecated
HTTP+SSE transport.

**Claude OAuth thinking has no body.** That route returns empty thinking
blocks -- billed, with a signature and no text. Codex and Grok OAuth admit
auto-summaries; OpenRouter visible thinking is the upstream body.

**Context occupancy is `bytes/4`; the admission bound is not.** No provider
reports per-part token counts. Context categories convert the prepared
body's measured byte parts by four and label every occupying row `est.` The
total is the anchored measure (the last provider input count plus `bytes/4`
of the suffix since). That total decides when auto-compact fires, but only
once it is anchored; an unanchored total is shown and never fires
auto-compact by itself (chapter 01 section 10.3). Admission uses the
anchored item-delta bound, capped by the conservative whole-wire upper bound
and padded by the route margin (chapter 01 section 6.8).

**Prompt token counts are bytes over four.** The footprint budgets of
section 6.7 compare routes proportionally; they are not provider-accurate
token counts.

**SuperGrok publishes no plan or tier on its billing route,** so its usage
block carries no account line unless the billing body itself carries a
tier.

**Interrupt latency inside a composition cell is unmeasured.** A cell stops
at its next fuel slice, but no live measurement of cancel latency on a
running cell exists.
