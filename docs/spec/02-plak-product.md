# The Plak product

Plak has one actor host with two deployment shells (sections 4.6 and 4.8).
External clients speak wire protocol 14 to the host (section
4.4); the `plak` command line is one of them (section 5). This chapter governs what
the product stores, accepts, presents to models and operators, and refuses.

Chapter 00 owns layering and persisted versions, chapter 01 the library,
chapter 03 the agent tree, chapter 04 security, and chapter 07 the
configuration files. The hosted settings document is described here only
where behavior depends on it; its grammar is
`crates/hosting/plakd-wire-types/src/hosted_settings.rs`. The
[spec README](README.md) defines normative keywords. See the [native guide](../user-guide/self-hosting.md) and
[Cloudflare deployment guide](../../deploy/cloudflare/host/README.md).

## 1. Product shape

The product separates three services by authority:

- **The host.** `plakd-core` drives Home, Tree and Line. `plakd-cloudflare`
  binds them to SQLite Durable Objects on Cloudflare or local `workerd`
  (`deploy/cloudflare/host`). `plakd-native` binds the same actors to
  native Linux and macOS under `bin/plak-host`. The shells supply platform
  adapters, not a second actor runtime.
- **`plak-gateway`**, over `crates/hosting/plakd-gateway`: the machine's
  provider logins and API keys, served to callers over the gateway protocol.
  It runs no model, runner or agent tree.
- **`plak-runner`**, over `crates/hosting/plakd-runner`: the runner daemon,
  its `connect --stdio` bridge and its outbound edge uplink. It holds no provider
  credential and runs no model.

`install.sh` installs `plak`, `plak-gateway` and `plak-runner` from a
GitHub Release, into a versioned directory with links in the user's binary
directory. It refuses a release that ships `plakd` and names that release's
own installer instead.

There is no terminal UI, web UI or clipboard capture; the `plak` command
line is the one bundled client (section 5).
Clients own appearance, input editing, navigation and rendering; the host
owns catalogs, settings, admission, stores and every authority decision
(section 5).

### 1.1 The crate-set rule, from the product side

The dependency boundary is chapter 00's crate-set rule and chapter 06
section 3. `plakd-core` and both shells use the facade for runtime
work; none calls providers directly, runs a second inference loop, or
rebuilds canonical history from displayed text. Hosted runner and gateway
integrations use `plakous::runner::protocol` and `plakous::gateway`.

`crates/hosting/plakd-core/src/hosted/` owns line settings, the binding and
account vocabulary, the route capability registry, tool planning, product
rows and the projector, and, under `hosted/cloud/`, the object protocol and
the Home, Tree and Line actors. `crates/hosting/plakd-core/src/orchestration/`
owns the tree store and tree transitions. Each shell binds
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

`plakd-accounts` parses account identities and their aliases. A single route
registry, `crates/hosting/plakd-core/src/hosted/capabilities.rs`, owns route
policy: each route's credential family, fixed wire and hosted retrieval. It
does not select another route when an exact account is absent. Views are rebuildable
(section 2.6); the history index, usage events and logs are not recovery
authority.

## 2. Homes and files

Session state lives only in actor SQLite stores (section 2.2). The runner
and gateway have separate homes (sections 2.1 and 2.3); native and local
`workerd` deployments each own their state directory (section 4.6).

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
  `roots` are the workspace roots a host may name; a workspace outside
  every root is refused. Roots are consent, not containment. `hosts` is the
  allowlist of host identities, written by `plak-runner allow`. Outbound
  edge uplinks are configured either under singular `[edge]` or under
  named `[edges.<name>]` tables, never both simultaneously; `init-edge
  --name <edge>` inserts or updates `[edges.<name>]` (refusing when
  singular `[edge]` is present). Named edges MUST use 1 to 64 ASCII
  characters matching `[a-z0-9][a-z0-9_-]*`, and relay URLs and pinned
  `host_keys` MUST be unique across edges.
- `runner-id`, the runner's stable identity, created on first use, shared
  across all configured edges in the runner home.
- Per-edge uplink lock files (`edge.lock` for singular `[edge]`,
  `edge-<name>.lock` for `[edges.<name>]`), preventing concurrent
  `connect --edge --all` and `connect --edge --name <edge>` processes from
  racing the same edge. Under `[edges]`, `connect --edge` (or `--all`)
  runs every configured edge in isolated tasks sharing one runner home,
  `runner-id`, `roots` list and local protocol daemon, while keeping
  credentials, `host_key` pins and reconnect backoff strictly isolated per
  edge and exiting cleanly on SIGINT or SIGTERM.
- One build directory per runner protocol. Builds of one protocol share it.
  Its `version.json` pins the protocol before any mutable state opens; a
  directory recorded for another protocol, or with incomplete identity,
  refuses rather than sharing owner floors. It holds the owner floors, the
  private socket directory and the detached daemon's log.

The daemon exits after its idle period with nothing to keep. Owner leases,
jobs across an upgrade and the call journal follow chapter 01 section 8.4.

### 2.2 Hosted object storage

Each object owns its SQLite storage. Home and Tree each use one store.
Each object admits through one row that records its schema revision and
advances its durable generation (section 4.8). Admission creates or
validates the schema at the store's revision inside the admission
transaction. A store that raises its revision either migrates the previous
revision forward there or, under a declared format cut, refuses it (section
4.8); admission never lowers a written revision. An object whose storage holds a revision
newer than the build reads answers `retry_later` without writing. Exact
table layouts and revision numbers are owned by the stores in
`crates/hosting/plakd-core/src/hosted/cloud/` and
`crates/hosting/plakd-core/src/orchestration/store/`.

- **Line.** One storage admission covers the line tables and the object
  protocol kernel. The line then takes ownership of one facade runtime
  session (chapter 01 section 5.2). On Durable Objects, `sessions-wasm-sql`
  shares the object's SQLite store and chunks history below the platform's
  row limit. On native, `lines/<id>/line.sqlite3` holds line and protocol
  state. `SessionBackend::open_hosted_sqlite` opens the separate
  `lines/<id>/session.sqlite3` for the session. The two files do not share
  a SQLite transaction. Each activation's open
  advances epoch 43 in place and takes the next writer generation.
  Every write checks that generation, so a write
  of an earlier activation fails. Storage that holds epoch-41 tables or a
  store older than `OLDEST_RUNTIME_FORMAT_EPOCH` is refused as unsupported.
- **Tree.** The tree store owns nodes, attempts, mail and the product rows
  of section 2.6. The tree admits through its tree store.
- **Home.** Home keeps the home identity, settings revisions, runner pins,
  directory rows, creation and stop receipts, session lifecycle overrides
  (title, archive and delete), projects, the main folder of each session's
  checkout, usage events, staged images and the history
  index. Usage events, staged images and history entries are bounded; the
  bounds are in Home's code.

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
rows to below both bounds, with one leading truncation mark; rebuild trims
identically. Orphaned nested activity is ungrouped. The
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
resolves the `xai` key slot; bare `xai` is refused as an unknown account.
These accounts never fall back to a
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
catalog. The OpenAI Platform, Anthropic and xAI routes take a reviewed model
and require a template effort that model publishes; the last two bound input
at the model's working window and output at its own limit. Claude and
SuperGrok take an enrolled model; Codex and SuperGrok read their catalogs
through the gateway, possibly from Home's shared catalogs (section 4.7). A
subscription line refuses an account whose gateway facts do not show current consent to
the pinned compatibility notice. Reviewed rows live in
`crates/hosting/plakd-core/src/hosted/capabilities.rs` and the provider route
code (chapter 01 section 6.3).

Every subscription catalog read, refresh and inference dispatch of a line
takes a permit from the request gate of the line's session construction.
Each root turn and compaction claims its own inference allowance from it,
sized for the round ceiling, the wrap-up round and replays, so a long-lived
Line object's turns never share one spent allowance.

Live facts can narrow effort, input and output limits; attempted expansion
is refused. Effort is explicit; a supported `none` is not omission. An
advertised effort is usable on the wire. Chapter 01 section 6.3 owns model
family rules, working windows, window measurement and provider-specific
limits.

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

**MCP and deployment secrets.** Workers reach MCP servers over a service
binding or Fetch. A bearer token, when required, comes from a
named Worker secret or from the credential gateway as account
`mcp-<server>`. The gateway relays only to the exact URL its `gateway.toml` pins, by
POST or by the DELETE that closes an MCP session, audited and subject to
its kill switch (section 4.7). Plak runs no
MCP OAuth login and stores no MCP login state. A server's binding and secret may not name the
Worker's own bindings, secrets or variables.

### 2.4 Session history index

A root line sends the user and assistant prose of each commit to Home's
history index, best-effort like usage recording. Home redacts
credential-shaped text, bounds each entry and the number of entries, and
deletes a session's history with the session. The index is a search aid,
not conversation, recovery or replay authority.

Every root line offers the read-only `sessions_list`, `sessions_search`,
`sessions_read` and `sessions_query` tools. Home answers them in a
transaction it rolls back. `list_machines` (chapter 03 section 4.8) takes
the same path to Home. `sessions_search` uses the full-text index and
falls back to a literal phrase. `sessions_query` admits exactly one
`SELECT` or `WITH` statement over the read-only views Home defines for it
and the full-text index, checked token by token with comments removed, and
bounds its rows and bytes. The admitted relations and bounds are owned by
`crates/hosting/plakd-core/src/hosted/cloud/home/history.rs`.

### 2.5 Versioned state

The actor stores of section 2.2 are versioned three ways:

- **Runtime sessions.** Line objects store runtime sessions under chapter
  00's runtime rules, which declare format epochs and their cuts. A line
  whose session store is older than the oldest epoch the build reads in
  place is refused before admission writes anything: it answers every
  delivery fenced, and its tree may still erase it.
- **Object stores and the object protocol.** Rollout depends on the
  shell (section 4.6). Admission never lowers a written revision and
  refuses stores outside the supported range (section 4.8).
  A store revision that a previous build cannot read is a
  rollback barrier: once an object activates on it, rolling code back
  requires restoring a pre-migration snapshot (`plak-host restore`) on
  native or starting a fresh hosted home on Cloudflare (section 4.6).
  Before deploying such a revision the owner keeps a copy of the settings
  document (`GET /admin/settings`).
- **The settings document.** Home accepts only the settings document
  revision its reader names and refuses any other. Each accepted push
  gets the next settings revision. Home keeps the current revision and
  every revision a session creation records, and a tree reads the revision
  it recorded at creation (section 4.1).

The hosted home and tree stores and the object protocol carry no
compatibility claim across hosted homes. A change that is not an additive
revision starts a fresh hosted home.

Gateway and runner state follow their own version rules: the gateway
protocol serves its own and the previous version (section 4.7), and the
runner keys its state by runner protocol (section 2.1), and no runner state
crosses protocols (chapter 01 section 8.4).

#### 2.5.1 The portable carrier

The facade's portable session history is the sole carrier of conversation
between lines. It holds one quiescent head's committed canonical history
and session-owned named values, plus the account and model its provider
replay material is bound to. It carries no live operation ledger, context
anchors, stored continuation cursors or provider continuation. Provider-opaque replay
material (encrypted reasoning, thinking signatures, opaque items, native
compaction items) seeds the destination only when the destination binds
the same account and model; otherwise it is stripped. The facade validates
neutral content and creates a genesis in the destination (chapter 01
section 5.10). The carrier is `crates/plakous/src/sessions/portable.rs`.

On the hosted host, live seeding and strict import move history only within
one home; moving a settled export into another home requires explicit
owner-authorized adoption below. A seeded
tree create records a `HistorySeed` naming the source line, its exact head
and the seed commitment `history_digest`. The commitment covers the source
line and head, the replay account and model, every segment identity in order,
each named value's canonical bytes, and any settled, undelivered terminal job
notices carried by the export; it excludes the destination create.
The destination line fetches the source line's export of that head and lets
the facade install it only if its commitment equals the recorded digest
(chapter 03 section 14.4). A mismatch or an unexportable head settles the
line `seed_refused` and reports `TreeRequest::SeedRefused` to its tree; a
transient export failure backs off and retries.

Seeding never runs historical tools, children or workflows. The destination
starts with no provider continuation. The carrier is never excerpted to fit
a window; capacity for the seeded history follows chapter 01 section 10.

The owner backs up and restores a session with the session export document
(section 3.1). Home writes version 16: the format, version and kind envelope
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
through the seeded creation a fork makes. By default (`POST /admin/import`),
Home refuses a document of another home, since its binding names that home's
settings revision; a runner name no longer paired with the document's machine;
a settings revision the home no longer keeps; and a workspace the runner's
`workspace.validate` refuses. Under owner-authorized adoption
(`POST /admin/import/adopt`), Home accepts a document from another home: it
still verifies the envelope, version, `history_digest`, seed commitment,
`HISTORY_RPC_BYTES` bound, and workspace consent on the target runner, but
rebinds `runner.runner_id` to this home's currently paired machine for
`runner.name` (refusing if that runner name is not paired) and rebinds
`settings_revision` to this home's latest settings revision (refusing if this
home has no settings revision yet, or if that revision does not define the
document's frozen root template and every frozen roster template with the
bound model, provider kind and required endpoint) while keeping the document's
frozen binding and projected rows. A runner that does not answer leaves the check to open, as
for creation (section 4.4). Home stages the document's root export in its own
storage under the seed `(line, head, digest)`. A seeded line reads the history
from Home's stage before asking the source line, so a restore works after the
source session was deleted or moved across homes, and still admits it only if
its commitment equals the recorded digest; a tampered history settles
`seed_refused`. The stage is dropped when the last session restored from it is
deleted. Importing the same document twice creates two sessions.

The document carries canonical history segments, not runtime rows, so a
runtime format cut that leaves the history and binding encodings alone does
not change it. At such a cut the owner lets each session settle on the old
build, exports it, deploys the new build and imports the document into the
same home (or adopts it into a fresh home with `POST /admin/import/adopt`). A
session whose turn has not settled cannot be exported, and the cut does not
migrate one in place. A cut that changes those encodings bumps the document
version, and the previous version's sessions do not cross it.

Readers admit version 16 and the previous version 15 by envelope only
(chapter 00, persisted versions). Home restores only version 16 and refuses
a version 15 document with its reason. Sessions of a retired hosted home move
into a fresh one only under explicit owner adoption (`POST /admin/import/adopt`).

#### 2.5.2 Session lifecycle: rename, archive, delete

Rename, archive and delete are wire requests to Home (section 4.4). They
name a session by its id; Home resolves the owning tree from its directory
and answers `unknown_session` for any other id.

Rename sets or clears a Home title override, not the generated title,
binding or history. A title is bounded in Unicode scalars and UTF-8 bytes,
has some non-whitespace and no control characters, and is never trimmed or
truncated (`validate_title` in
`crates/hosting/plakd-wire-types/src/wire/lifecycle.rs`). An invalid title
answers `invalid_title` with its closed reason.

A session without an override is listed with a generated title: the start
of its first message on one line, cut at a word (`listed_title` in
`crates/hosting/plakd-core/src/hosted/product/mod.rs`). The text redactor
([04 §5](04-security-and-boundaries.md#5-redaction)) reads the whole message
before the cut. A fork or an import takes the title from the first message
it carries, without its image chips. A first message of images alone gives
no title. The title costs no model call, later messages do not change it,
and clearing the override lists it again. An export carries only the
override, so `import-all` never turns a generated title into one.

Archive sets or clears the archive override. It is reversible, starts and
stops no work and repeats as a no-op. Directory reads omit archived
sessions unless the request includes them.

Delete refuses `busy_session` while Home still has undelivered requests for
the tree, or while the tree does not agree to close for deletion. A root
prompt its line has not started is withdrawn first (section 4.1), and a
turn the root line already ended has its unacknowledged facts delivered
to the tree at once rather than after the line's redelivery backoff; Home
waits briefly for either to close the tree. Once
both pass, Home commits the deletion, removing the session's directory row,
history and lifecycle state. Only after that commit does Home
ask the tree to forget itself, which erases the tree and its lines, except
for a Tree refused under a format cut (section 4.8), which erases only
itself. If that request fails, the session stays deleted and the object
storage is kept.

A line that has not ended yet refuses to be erased, and the tree asks it
again when a backoff runs out. Whatever wakes the tree before then makes it
ask too, and a refusal then keeps the time already set: only a wait that ran
out lengthens the next one. That time lives in the activation, so the first
refusal after the tree starts again also counts.

An erased tree or line leaves no store behind. On native, an alarm that was
on its way during the erase finds neither an open actor nor a store file and
does nothing, instead of opening an empty store. When the host did not erase
the missing file itself, it logs a warning that names the actor.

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
written once. The root profile is frozen in the tree's genesis epoch.
Freeze root tools once, at first runtime
create for the exact template tuple, and copy them to successors without
rewriting. The runner identity copy is display only. Lifecycle flags and
labels are revision-fenced and excluded from runtime saves. The immutable
construction locator is set once, not the applied head. An existing view
wins even if its head is absent; without views, use the construction
locator to find genesis.

Read `first_prompt` from the first user row; never store it separately.
Write queue revisions, submissions, notices and attention receipts as
intents. The runtime owns admitted unsettled work; only its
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

**Row origins.** The projector notes what a transcript row came from: the
message whose command it shows, with the turn that message started or joined,
or the model reply that its text and direct tool calls belong to. The notice
of a refused message names that message, and no turn. A steer names no command
in the feed; accepted steers of a turn apply in the order they were accepted,
and once that order is lost no later steer of the turn is named. An unnamed row
means that its origin is not known. Neither position nor text ever decides it:
two devices can send the same words.

**Successors.** The source cursor transaction joins a rebind or fork's
branch fact and publishes binding, notices and successor intents together.
Seed exact target views at the branch unless retention or a refused seed
needs a rebuild; never overwrite an existing cursor or take later source
work. Replay never rewinds a projected target. A refused page publishes
nothing. A deleted target with a retained identity settles without
resurrection.

**Row provenance.** Each persisted field has exactly one source: (a) a feed
record including its commit stamp, (b) a bounded checkpoint read, (c) an
intent join, (d) an anchored host notice in the product lane, or (e) the
unfinished reply that a Line sends with a turn's terminal (below). A
live-only field is absent from persistence and every rebuild. Root and child
rows share canonical order and assembly for prose, image chips, visible
reasoning, mail and calls; adapters own ordering, lineage, process subjects,
compaction identity and stamps. Hidden reasoning adds no display boundary.
Streamed partial output and thinking elapsed time are live only, apart from
an unfinished reply. Assistant text and visible reasoning follow committed
history, keyed at the round's completed provider decision before its calls.
User text comes from committed prompt history; time comes only from the
exact accepted submission. Steering rows come from application, never
acceptance.

**Unfinished replies.** A turn that ends without its last reply, because the
user stopped it, an account reached its limit, the provider failed or a
command's outcome is unknown, keeps the text of that reply for the reader.
The runtime commits none of it, so the feed does not have it, and neither
the session's model nor a parent agent is ever told it: a sub-agent's result
is only what a completed turn said. The Line holds the turn's terminal back
until it has read the turn's last text, and sends both in one page. It sends
only the text since the reply's last start, at most its last 256 KiB as JSON
behind the truncation marker, and none when it lost any of it or when the
terminal's record leaves no room for it. The terminal always goes. The
projector takes the text for an `Assistant` row that names its reply, before
the row that tells how the turn ended, unless the history has that reply. A
completed or refused turn keeps none. The text is not authority. In these
cases it is lost, and every other row stays the same, apart from what the
transcript bound drops:

- The Line stops before it queued the page: a crash during the reply, or
  between the turn's end and that commit. The marker comes from the feed.
- The Tree applies the terminal from another page: a rebuild from the feed,
  or a Line that sends its records again.
- A Tree of an older build ignores the text and shows only the marker, and
  does not gain it later.

An export and a fork carry it like any other row, within their bounds. An
automatic turn after an account limit is a new turn with its own rows below.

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

The pure projector sees ordered feed facts, the intent snapshot, bounded
read-only facade checkpoints and the page's unfinished reply, not clock,
configuration, environment or live events (chapter 01 sections 5.11 and 12).
It reads the page before intents and skips applied facts. A missing required read refuses the page. Commit
changed views and the cursor by CAS; retry a busy or moved cursor without
publishing uncommitted data. Sibling facts only advance the cursor unless
branching here. Inherit notices strictly below the branch. The same
projector handles live line facts, open, recovery and rebuild. Emit only
newly settled or changed calls. Streaming does not wait on projection.

**Rebuild from empty.** With a complete feed and checkpoints, rebuild equals
incremental projection, including sealed reasoning, except for the text of
unfinished replies and what the transcript bound keeps beside it. Recurse
through source lineage and notices strictly before the branch, then branch
and target facts. If a checkpoint was pruned, try the entry identity at head; missing
means earlier output was not retained. A behind-retention rebuild seeds only
its branch's current head and bounded tail, adds a leading truncation mark
and restarts counters from the floor. Retained activity cannot precede or
evict the seeded tail. Without creation, only the runtime identity derived
from the create operation proves creation.

**Ordering product rows against runtime rows.** The immutable `RowKey` is
anchor, lane and ordinal. Runtime rows use the deriving sequence, runtime
lane and row order; replacing a call keeps that key. An unfinished reply
takes the prose position of the sequence before its turn's terminal, so the
terminal's rows have the same keys with and without it. Notices use the
applied cursor, product lane and store counter. A notice follows what its author
could see, before later facts, even on rebuild. Keys, not call ids,
distinguish committed rows. Truncated calls leave tombstones until turn end;
a late result cannot restore or recount them.

The shared presentation schema keeps original keys and a scope-local
revision. The truncation sentinel keys before every other row
(`RowKey::TRUNCATION`). Provisional keys start at anchor 2^63, are attachment-local
and never persist. Semantic tool identity retains expansion, detail and
timing across replacement. A pending notice keeps its provisional identity
through reload, sorts after committed rows and deduplicates by durable
intent id. Apply atomic, ordered, disjoint, bounded patches only to the exact
scope and baseline with an advancing revision; a refusal keeps the baseline
and requests a fresh snapshot. Revisions are not durable cursors. Exact
fields, bounds and repair ordinals are owned by `plakd-wire-types` and
the hosted presentation code.

**Exactly-once submission.**

1. Persist exact command bytes before submit; the
   acknowledgement watermark is not its outcome.
2. After a reset, project to tail under the new lease before sending. A
   present fact settles first. Otherwise an immutable anchor below the
   retained feed consumes silently; never fabricate a fact, counter, notice
   or successor deletion. A newer unresolved command retries only its exact
   bytes and identity and uses its recorded result, never another
   execution. A steer cannot change target. A host wake is withdrawn with
   its item and unread batch and never resubmitted.
3. After tail projection, an accepted Duplicate with no acceptance and a
   nonzero retained floor consumes regardless of the acknowledgement
   watermark; with a full feed it is an integrity refusal. Reclaimed also
   consumes. These atomically remove the item with one result-lost notice
   and no new runtime row or counter.
4. A recorded refusal settles from the feed. A definite unrecorded command
   refusal removes the submission, not the item. OutcomeUnknown stays
   pending. Paid compaction is not resent after admission; only the runtime
   closes it.

A new root, steer or workflow requires the cursor at the last observed tail.

## 3. Operator surfaces

Both shells expose the owner admin routes for Home. The Cloudflare shell
is deployed and configured, not invoked through a host command line. The
native host, gateway and runner each have their own command line.

**Native host.** `plak-host init` provisions the host (auto-generating a
lowercase UUID v4 Home ID when `--home-id` is omitted, without altering an
existing Home) and `serve` runs it in the foreground. `status` reports host
state, `doctor` checks configuration and health, `drain` requests graceful
shutdown, `backup` snapshots actor storage, and `restore <snapshot>` restores
verified actor databases while the host is stopped (refusing running hosts,
corrupt databases, or secret-tainted snapshots while preserving `runners.toml`
and `backups/`; section 4.6). `token add [--out FILE]`, `token list` and
`token revoke` manage named device tokens; `--out` writes the raw bearer
atomically to an `0600` regular file (`O_NOFOLLOW`, owner-only parent, outside
host-managed paths and `state_dir`) without printing the token to stdout.
`settings init|get|push` generates a minimal validated settings document,
reads current settings and `ETag`, and pushes settings over `admin.sock`
under `If-Match` compare-and-swap. `init` and `push` refuse a template that
its line would refuse whatever the provider answers. `push` passes one that
the host holds already with the same account, model, effort, tier and first
fault, with a warning on stderr, unless a profile newly reaches it (as its
root, in its working set or through `spawns`) or newly has it as its root. A
session can also start from a template by name, outside any profile; for those
`push` only warns. It reports a stale `--if-match` before it checks the
document.
`runner invite|pair|list|rm` manages dynamic runners persisted in `<state_dir>/runners.toml` (`0600`, `O_NOFOLLOW`,
configurable via `runners_file` in `host.toml`), merged with static
`[runners.*]` entries in `host.toml` where static entries always take
precedence. `bin/plak-host/src/main.rs` owns the command grammar.

The `0600` Unix admin socket verifies the peer UID and serves `/admin/*`
plus the local-only `GET /_host/status`, `POST /_host/drain`,
`POST /_host/backup`, `GET /_host/runners` and `DELETE /_host/runners/<name>`.
Dynamic runner persistence (`runners.toml`) is mutated only via the local
peer-UID-verified `admin.sock` (`POST /admin/runners/<name>/pair` and
`DELETE /_host/runners/<name>`) or offline under `host.lock`, never via
`/api/*`, `PUT /api/settings`, or remote TCP `/admin/*`; live pairing and
removal hot-reload the host's runner registry immediately with zero host
restart and disconnect superseded or removed relay slots. Token edits are not
HTTP routes. While the host runs, `token add` and `token revoke` use a sibling
`0600` socket formed by appending `.t` to the admin socket path (`admin.sock.t`
by default). Both ends verify the peer UID. The host listens on the token
socket before it answers on the admin socket or reports itself ready. Offline
edits require exclusive ownership of `host.lock`.

### 3.1 The owner admin routes

`/admin/*` is home-owner authority (chapter 04 section 2.12). Ingress
(section 4.5) authenticates it apart from browser traffic and refuses it
with an `Origin` header, a query string or an upgrade. Home rechecks the
owner identity and its expiry before acting and again before committing a
change that read a request body. The routes are owned by
`plakd_core::ingress` and the Home actor:

- `GET /admin/settings` returns the current settings document and its ETag,
  the quoted settings revision. Before the first push the document is
  `null` and the ETag is `"0"`.
- `PUT /admin/settings` pushes a whole `HostedSettings` document. It requires
  one strong `If-Match: "<revision>"`; without it the answer is `428`. A
  stale revision answers `412` and changes nothing; an invalid document
  answers `400` with its reason as text, an unreadable one a bare `400`.
  Success answers `204` with the new ETag, wakes the wire's settings readers
  and closes every socket of a principal the new document no longer allows.
  Settings documents cannot set runner pins.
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
  genesis or Home does not list the session yet (section 4.4), `409` with
  the refusal, `413` for an empty or oversized body and `422` for a document
  this home cannot read. An import has no request id, so sending it again
  makes a second session. After `202` a client finds the session by the tree
  of its directory row, which `plak ls --json` prints as `tree_id`.
- `POST /admin/import/adopt` restores an export document from another home
  under owner authority (section 2.5.1). It uses the same response shapes and
  status codes as `POST /admin/import`, refusing `409` when the document's
  runner name is not paired on this home, when this home has no settings
  revision, when the latest settings revision lacks or disagrees with the
  document's frozen root or roster template bindings, or when the target
  runner refuses the workspace.
- `PUT /admin/test/runner-pins/<name>` stages a runner pin without pairing
  proof. It exists only when the deployment enables `HOME_TEST_HOOKS`;
  `check-config.py` refuses that variable outside the `preview` environment.

An allowlisted browser principal may also read the settings document and
push one with `PUT /api/settings` under the same `If-Match` rule, but a
browser push MUST NOT change `principals` or `line_tools`: both change only
through the owner's route, so a browser session can neither lock itself out,
widen access, nor point a line tool's bearer secret or binding at a server
of its own.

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

- **File-only verbs** need no running service: `init [--tcp IP:PORT]`,
  `status --dry-run` and `audit [--since] [--caller]`. `serve` starts the
  service from the home's files.
- **Service controls and probes** use the running service's local admin link:
  `status`, `check [--json]`, `doctor`, `caller add|list|rm|rotate`,
  `disable [--account] [--caller] [--cut]`, `enable [--account] [--caller]`
  and `drain`. Section 4.7 defines the service verbs.
- **Account verbs** go to this home's running service over its local admin
  link: `accounts [ACCOUNT]`, `login ACCOUNT`, `logout ACCOUNT [--local]`,
  `refresh ACCOUNT`, `key set|clear ACCOUNT`, `key status [ACCOUNT]`, `key check [ACCOUNT]` and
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
and dropped, so `<command> runner connect --stdio` is the same as
`<command> connect --stdio`.

- `serve` serves this machine's runner daemon in the foreground until it is
  idle.
- `connect --stdio [--no-start]` bridges standard streams to the daemon,
  starting it when absent unless `--no-start` is set. `connect --edge [--name EDGE | --all]`
  runs the outbound edge uplink(s) to the relay(s) and exits cleanly on SIGINT
  or SIGTERM: under singular `[edge]` it rejects `--name`, while under
  `[edges.<name>]` omitting `--name` or passing `--all` supervises every
  configured edge concurrently and `--name EDGE` runs only that edge. To a
  relay that asks, it reports the machine's load and readings once a minute,
  and to a host that watches, every two seconds (chapter 01 section 8.4).
  They grant nothing. Exactly one of `--stdio` or `--edge` is required.
- `allow HOST_ID [--edge-key KEY [--name EDGE]]` adds the host identity to the
  `runner.toml` allowlist, keeping the rest of the file as written. With
  `--edge-key` it also pins that host's edge public key on `[edge]` or
  `[edges.<edge>]` (inferring the unique matching `[edges.<edge>]` when
  `--name` is omitted). Consent is written under a lock and only when it
  changed, and the updated file must still parse.
- `identity [--key-file FILE] [--json]` prints public machine identity
  (`fingerprint`, existing `runner_id`, `protocol`, `runner_key` and
  configured edge summaries) without creating a runner ID or endpoint key.
- `init-edge --home-id UUID --host-key KEY (--url URL | --url-template URL) --token-file FILE [--key-file FILE] [--replace-key] [--root DIR]... [--name EDGE] [--runner-name ALIAS] [--force] [--json]`
  validates a path-only private relay credential file (`0600` in an owned
  `0700` directory), creates or reuses the endpoint key (defaulting to
  `$PLAK_HOME/edge/runner.key` for singular `[edge]` and
  `$PLAK_HOME/edge/<edge>.key` for `[edges.<edge>]`, and refusing
  `--replace-key` when another configured edge shares the same key file or
  inode), atomically updates `runner.toml` with `[edge]` (when `--name` is
  omitted) or `[edges.<edge>]` (when `--name` is set, refusing `[edge]` ↔
  `[edges]` conflicts), `hosts`, `host_keys` and any `--root` entries under
  the consent lock, and prints the matching `plak-host runner pair` command.
- `edge-key generate FILE [--replace]` exclusively creates a private mode
  0600 endpoint key file and prints only its public key; only `--replace`
  atomically replaces an existing safe file. `edge-key public FILE` prints
  the public key of an existing pair. Neither follows links or prints
  private key bytes.
- `telemetry init --listen IP:PORT --client-key KEY... [--allow-lan] [--key-file FILE] [--no-processes] [--replace-key] [--force] [--json]`
  configures optional `[telemetry]` in `runner.toml` under the consent lock
  with a dedicated `0600` Ed25519 keypair cryptographically distinct from
  every `[edge]`/`[edges.*]` key and all protected runner files.
  `telemetry serve` runs the direct read-only mTLS 1.3 listener standalone in
  the foreground until SIGINT or SIGTERM.
- `ps` lists the lines and jobs this machine's daemon holds, without job
  bodies. `status` prints the runner home, the build identity, the
  configuration path with its root and host counts, every configured edge
  uplink without secrets, and then `ps`.
- `stop` stops the daemons of all protocols in this runner home. A running
  edge uplink can start a daemon again.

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

A hosted line compiles the Direct composition, or a template's
`code-mode-js` or `code-mode-py` composition (section 6.5);
`plakous-default` follows the model's row. Template tool
selections the route or deployment does not support, a template without a
paired runner, an `openai-compat` template in a home whose settings name no
endpoint, and native mint configuration on a spawned
child all refuse line settings rather than being skipped
(`crates/hosting/plakd-core/src/hosted/line_settings.rs`). A template's
optional tools qualify per route
(`crates/hosting/plakd-core/src/hosted/tool_plan/route.rs`). The hosted
wrappers and `image_gen` call the configured route's own ports, which
subscription routes relay through the gateway. `fetch_url` uses the
isolate's Fetch on Workers and an isolated public-only HTTP client on
native (chapter 04 section 2.8). Settings or deployment line tools add MCP
servers and tool exposure per template (section 4.8).

A turn settles only on a published feed fact naming its command: its
`CommandRejected` or its single `TurnTerminal`. A start the runtime refused
without recording it is retried with exponential backoff, or after the
session is released and reopened when the driver shut down, and is re-issued
under the same command id. After a bounded number of consecutive refused
starts without a retry hint, the line settles `refused` and reports
`TreeRequest::LineRefused` with its reason. A child refused before the first
turn of its attempt fails that attempt `line_refused`; one refused later stays
`recovery_required`; neither runs again (chapter 03 section 14.2). For a root,
the tree withdraws every root command the line had not settled, keeping a
receipt the line already gave, and posts one error row naming the reason with the
recover remedy unless the refusal is permanently unrecoverable in place (such as
a non-quiescent incompatible-build checkpoint), in which case obsolete
`recover_session` remedies on earlier notices are also cleared; no feed fact is
fabricated. The session is then idle and deletable, and the root takes no
command until the operator's recover reopens its line, except that a fresh root
prompt or recover on a root held in `recovery_required` from a prior
incompatible-build refusal probes the root line for quiescent in-place
continuation (section 4.8). A transient configure failure (settings read, gateway
custody, discovery) backs off without counting toward that bound; a
deterministic configure refusal refuses the line at once. A refused session
open refuses the line at once when no retry can change it: it names a frozen
binding input the current configuration reconstructs differently or another
provider account, or its kind holds until something outside the line changes
(`crates/hosting/plakd-core/src/hosted/cloud/line/actor.rs`). An open
refused only because the selected credential cannot produce fresh runtime
authority now, with no changed binding input or account, is an outage of the
credential's authority: it backs off as a transient configure failure does
and never counts toward the bound. A prompt that finds no other one running
ends the configure backoff that an earlier failure left, as does the next
prompt after a withdrawn one, so each is tried and answered for at once.
While a root's unstarted prompt waits on
such a backoff or for a runner channel, the line reports to the tree each
failure whose reason is not the one it reported last. It queues no report
while the tree has yet to take one of that prompt, so an unreachable tree
piles up none. When the tree takes a report and a later try failed too, the
line tries once more at once, so the tree does not keep a reason that no
longer holds. The root's transcript shows one retry notice that gives the
latest redacted reason and says plak keeps retrying. Its row changes in place
under the id `prompt-waiting:<command>`, which the previous host release
reads, and an attached transcript's position digests that row. Only when a
sign-in to the line's account is known to end the wait does the notice have
the `login` remedy that names the account, and the backoff then grows to an
hour (`LOGIN_RETRY_MS`), because Home wakes the line after a sign-in through
it (section 4.7): a login that is missing, ended or unusable, or whose notice
is not accepted, but not one that a newer build wrote, which the gateway
keeps, nor another notice revision at the gateway. The notice goes when the
prompt starts, settles or is withdrawn. Clients show it as the state of the
prompt and not as a row or step of the transcript, with the reason, the
sign-in where the remedy names an account, and the way to withdraw the prompt.
`Recover` has a line that backs off try at once, and starts no second try
while one runs. An interrupt while no root turn runs withdraws that prompt
unless the session's feed recorded its start, and the tree withdraws it as a
deleted follow-up. Any other open failure, including one of the line's own
session store, backs off and counts toward that bound. A reset after
dispatch reopens the session, which reattaches to the gateway v3 response
journal (chapter 01 section 5.5); without journal evidence the round settles
as an abandoned model request. It is never redispatched.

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
terminal now carries unless that terminal already published it. A later
commit that leaves the head quiescent closed the turn and ends its
`recovery_required` pause; one commit that both ends and closes a turn keeps
the pause until the next prompt. The operator's recover reopens an idle or
refused line's session, which makes that commit, and then tells the tree that
the node can run. The line stores the request until both are done, so a restart or a
failed start does not lose it; a session that keeps failing to open refuses
the line, and the next recover starts over. The wording is owned by
`crates/hosting/plakd-core/src/hosted/projection_text.rs`.

No terminal evidence means an unknown outcome. Projection debt alone is not
a fence. A pause holds prompts waiting at its start; the newest anchored
cause supplies its note.

Plakous schedules compaction, sendability and at most one follow-on (chapter
01 section 10.3). Leave unsent prompts queued and paused after a fold
refusal, with the exact outcome and remedy. A definite failure cannot
follow on; a retry is new paid work.

### 4.3 Topology and call detail

The tree owns topology (chapter 03 section 14.4). A line keys each topology
call by its turn and provider call id and sends it to the tree as
`TreeRequest::Topology` through the outbox; the answer comes from the tree's
receipt or, for a pending wait, its later wait result. Operator topology
requests on the wire travel through Home's durable outbox to the tree;
close and interrupt of a node are checked against the attached node's
topology grant. Operator mail reaches the root as a root
submission: urgent mail steers a running turn, otherwise it queues, and
the same mail sent again is one submission though the root started or
finished in between. Mail to
a sub-agent travels as `TreeRequest::MessageNode` (chapter 03 section 15.1).
Its client draft id fences it like a prompt, so a device that lost the answer
sends it again.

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
and the Worker's [socket code](../../deploy/cloudflare/host/src/home.mjs) carries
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
  key `hosted:<home id>`, the optional functions in `caps` that both sides
  named, no extension and no session, or
  `refused` (`version_mismatch` or `malformed`) and closes. A client that
  sends no `hello` within the handshake deadline is closed. Compare host
  generations for equality only; the generation advances on each Home
  activation because the earlier activation's live cache is gone. A
  hibernating socket keeps the generation it was welcomed with and refreshes
  its view on wake. A client that names `projects` in `hello.caps` finds it
  in `welcome.caps` and is sent project state on that socket. A client that
  does not is sent none, so one that refuses unknown fields keeps working.
  Home ignores a capability it does not know and names no other.
- **Requests.** Each request id gets one answer. Acceptance into the mailbox
  or outbox is not execution; effects arrive as observations. A refused
  request did nothing; an unknown outcome is separate and is never resent
  automatically. Requests and intents the hosted Home does not serve answer
  `unsupported` without effect (section 4.8, "Not hosted"). A submission
  (prompt, follow-up or steer) requires a client draft id, a canonical UUID;
  Home binds it to the exact text and image digest, and a reuse with
  different input is refused. One with images can have no text; the model
  gets the images and never the names of their files. Home knows the id
  for as long as the session exists, so the same request gets the first
  one's answer however late it comes and also once the session is
  archived. An archived session refuses a new one. Stops, closes and
  interrupts are known for a day.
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
  A row's `updated_at` is the session's last activity: the time any agent's
  turn in its tree started or ended, or its root line was refused. It never
  goes back, and a rename, an archive, an attach or streamed text does not
  move it.
  A row's `attention` follows its root. `usage_limit` names the root's
  account and its first quota failure; a prompt or a completed turn ends it,
  and a wake that starts or fails again leaves it as it was.
  Its `continue_at` says when the host goes on by itself (section 4.4.1). A
  row's `account` is the account its root runs on, also after a move. A row
  that its tree last published before trees sent it has none until the
  session changes. Both are sent only to a client whose Hello names
  `root_account`.
  `context_capacity` and `recovery_required` are the joined pause cause
  (section 2.6) at the time of the pause. A refused root line is also
  `recovery_required`, at the row's `updated_at`, and a row carries at most
  one: the pause's time wins while both hold. `live_work.children` counts
  pending, running and sealing descendants; the tree has no held children
  and does not know its runner's processes, so both stay 0.
  Directory reads never open a tree or a line.
  On a socket that asked for projects a row's `project` is the id and name of
  the project its session belongs to: the one it is being cloned for, else
  the project whose folder on the session's machine is the main folder of its
  checkout. Home asks the runner for that main folder when it creates the
  session, so a worktree or workspace beside the clone belongs too, and a
  second clone inside the project's folder does not, nor does a folder the
  runner refuses. Only when the runner
  named none is it the project whose folder most closely holds the session's.
  The session stores no project: a watch gets its rows again when a project
  changes.
- **Creation.** `new_session {runner, workspace, profile?, request_id}` is
  idempotent on `request_id`. Home reserves one tree per creation request
  and answers `created` only once it holds the new tree's committed genesis
  receipt and the session's directory row, so the next request can name the
  session. The row can come after the receipt: Home waits for it briefly
  without holding up other connections, then answers that the creation is
  pending and keeps the receipt. That is no refusal: the session may exist. A
  connection's requests are answered in order, so after one such answer Home
  MUST NOT hold up that connection for another creation until the overdue row
  has come. A replay returns the same result under the same rule, and
  differing input cannot reuse the id. One whose session is listed is answered
  `created` meanwhile and does not end the stall. A fork's `moved` and an
  import's `created` (section 3.1) wait the same way.
  A creation may carry an inline root template, model and account choices
  instead of a profile ([§4.4.1](#441-session-account-choice)). Every hosted
  session names a paired runner; there is no `local` placement. Before
  reserving, Home asks the paired runner to `workspace.validate` the
  workspace as spelled and refuses the creation with
  the runner's verdict, naming the canonical spelling when it has one; a
  runner that is offline, unrouted or without the workspace verbs leaves the
  check to the runner when the session opens the workspace. A replayed
  `request_id` returns its recorded result whatever the verdict.
  `new_project_session {runner, project, profile?, request_id}` is the same
  creation from a stored project. It starts in the project's folder on that
  machine, once the runner confirmed again that it is the main folder of a
  clone of that repository. Without one, Home asks the runner where a clone
  goes and the session starts by cloning there (chapter 03 section 14.4). A
  folder that holds something else now, an occupied destination, an offline
  runner and one too old for projects are refused before anything is
  reserved. The project's default profile applies when
  the creation names no profile, template or model. Once the clone is there
  Home stores it as the project's folder on that machine, unless the project
  was deleted or given another repository meanwhile.
  `session_options` reads the paired runners with their known presence, the
  profiles, one row per settings template, the gateway's accounts by
  provider kind and an optional workspace probe. A template is ready when the
  gateway reports its kind's default account ready, the account a session
  binds without a choice, and not ready, with a reason, when it does not. A
  profile row names the kinds its root and cards bind. Home reads the accounts from the gateway's account list
  for a bounded time; a gateway that does not answer in time leaves the
  answer without accounts and every template not evaluated. The model catalog
  stays empty.
- **Attach.** An attach names a node of a tree this Home owns; any other is
  `unknown_node`. The owning tree renders the bounded committed viewport and
  Home relays it. An exact retained committed revision can be reused; an
  unavailable revision or a live gap gets a fresh snapshot. Home frames live
  text against a bounded, evictable segment; recovery never invents missing
  text. A root attachment may open one child's transcript: Home sends that
  child's snapshot and then patches and live text scoped to the agent on the
  same attachment (chapter 03 section 16), re-baselining when a patch cannot
  apply, and leaves the root's own view unchanged. Older history and exact row slices are separate reads.
  A client that names `row_origins` in `hello.caps` is told the origin of each
  row of the attached node's own transcript (section 2.6), in snapshots and in
  older history, and whether the rows hold all that came before a live reply.
  It then gets no `transcript_admission`. Any other client sees no change.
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
frozen epoch, on the account its root runs on now, and refuses another
account. The hosted host refuses every profile-apply request as `unsupported`.
Only the user changes a session's account: the host never falls back to
another account or route.

**A limit.** A client whose Hello names `root_account` is shown the root's
account with a root attachment: the limit it is under, the turn that limit
stopped, the ready accounts of the same kind and, if the provider said so, when
the limit resets. The limit lasts as long as the session list names it, until a
turn gets an answer, the user sends a prompt or the root moves. A turn the host
starts meanwhile never replaces the stopped turn, however it ends; if it meets
the limit again, only the reset time changes. The projector stores the stopped
turn with the limit and clears both together; neither time nor a later turn
names it. A limit that a host without that field stored has only a time. Its
turn is the newest root turn if an operator's prompt started that one, because
such a prompt ends an earlier limit; it is stored before the next turn starts.
Otherwise the turn is unknown: the view names no limit, a request that names a
turn is refused with that reason, and a move resubmits nothing and says so in a
warning row. A client that did not name the
capability gets `unsupported` for the three requests below, before anything
else about them is checked. The reset time is a fact of the live error only. No
runtime record stores it; the line tells the tree once, in a durable message,
so a line that dies before that never offers a continue.

**Continue at the reset.** `continue_at_reset` names the failed turn and is
refused while the root runs a turn, without that failed turn, without a known
reset, or once that turn was resubmitted. The tree records the wait and arms a
timer for the reset, which every activation of the tree arms again. When it is
due, the tree submits one command whose identity derives from the failed turn,
so a turn is resubmitted at most once, whatever asks for it. The command
carries the failed turn's exact prompt when nothing was committed after that
prompt; otherwise it tells the root to go on from what its history holds, so no
tool that ran is asked for again.

`cancel_continue`, archiving the session and a new plain prompt end the wait;
a repeated or refused prompt starts nothing and leaves it. Home commits an
archive together with that cancel. An archived session refuses a new wait and
a new move; Home answers a repeat of an earlier request as before. During a
move the cancel withdraws the failed turn's resubmission, and the move goes on.
A follow-up sent during the wait is held in the queue and runs after the
resubmitted turn. A turn the host starts itself keeps the wait: another limit
moves it to that limit's reset, and a completed turn makes the resubmission
due at once.

**A move to another account.** `move_root_account` moves the root, and only
the root, to a ready account of its own kind. Model, title, transcript,
checkout and epoch stay. The request names the account the user saw and, to
resubmit it, the limited turn the user saw. The tree checks both in the
transaction that starts the move and refuses the request when either is out of
date, so a late one never resubmits newer work. A move needs the root to have
published its first record and to have no turn and no unrecorded background
process, whose command a refusal leaves out because it can hold secrets. It
does not wait for sub-agents (chapter 03 sections 1 and 2.1).

An account never changes inside a runtime session, because the old account's
private reasoning may not be replayed to another (chapter 01 sections 5.4 and
5.6). A move therefore makes a new root line in the same tree, seeded from the
old line's exact head with that reasoning stripped:

1. The tree records the move and asks the root's line to hold. The line
   publishes what it committed, releases its session and stands still. It
   sends each queued follow-up and recovered runner answer in a message of its
   own, then the head and history digest to seed from.
2. The tree passes that input to the new line and creates it with the seed.
   The input waits there in the paused queue under the same command ids, so
   its images stay with it.
3. The new line's first record decides the move. In the transaction that
   admits it, the tree puts the root on that line and account, ends the limit
   and the wait, and retires the old line. The new line numbers its records on
   from the session's last one, so a transcript keeps one order.

When the request named the limited turn, the tree then submits it under the same
command identity as a continue at the reset, so the two together resubmit it
at most once. The first plain prompt sent during the move takes its place and
runs ahead of every follow-up; a later one queues behind it. The first
turn on the new line ends with a notice that names both accounts, so that the
root can replace a sub-agent that is blocked on the old one. The notice is not
part of the user's prompt and no client is shown it as one.

Until the new line's first record every step can be undone. A refusal by
either line, or three minutes without that record, releases the old line,
closes the new one, and says in a warning row that the session stays where it
was. What was submitted meanwhile then goes to the old line, and a wait for
the reset goes on. A move under way refuses deletion, a fork, another move and
a continue. A line that a move left stays closed until the session is deleted,
and deletion erases it with the rest.

The frozen epoch holds the account choices of the creation, and the tree's
root node the account the root runs on. The last-root-turn view records the
newest root turn, which is what a resubmission reads. The protocol 14
vocabulary for account choice is defined in `plakd-wire-types`.

### 4.5 Ingress

`plakd_core::ingress` classifies requests and enforces route and origin
policy in both shells (chapter 04 section 2.12). Unknown `/api/*` paths
return `404`, never the asset fallback.

**Native ingress.** `TokenAuth` (Option 2b) checks named bearer tokens
against SHA-256 hashes in `tokens.toml`. A `user` authenticates for the
allowlisted principal; an `owner` authenticates only for admin routes.
`POST /auth/login` exchanges only a user token for an HMAC-authenticated
`HttpOnly; SameSite=Strict` cookie; owner tokens are refused. A host with a
web build shows a signed-out browser a sign-in page for it (chapter 04
section 2.10).
`POST /auth/logout` clears the cookie. Live revocation invalidates the token
and derived cookies and closes the principal's `/wire` sockets with `1008`.
Local administration uses a `0600` Unix socket with peer UID verification.

**Cloudflare ingress.** The Worker authenticates every served asset and
route before it reaches an object. Objects are reachable only through
bindings; incomplete deployment configuration refuses requests with `503`.

- **Browser traffic** requires HTTPS on the exact configured web origin.
  Only `GET` and `HEAD` are served, plus `PUT /api/settings`,
  `POST /api/gateway/status`, `POST /api/gateway/account/<account>`,
  `POST /api/runners/<name>/dirs`, `POST /api/runners/<name>/folder`,
  `PUT` and `DELETE /api/projects/<id>` and the session reads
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

**Shared application routes.**

- **Browser API reads.** `GET /api/gateway/status` is the gateway readiness
  read, with `GET /api/gateway/accounts` and
  `GET /api/gateway/account/<account>` as its account list and per-account
  forms (section 4.7). `GET /api/runners/status` reports each paired
  runner's live relay presence, unknown when the relay cannot say, with
  the machine load the runner last reported to the relay and the roots its
  last directory listing named, and
  `GET /api/settings` returns the settings document and its ETag.
- **Machines.** `GET /api/machines` answers every paired machine's readings,
  state and this host's working sessions there; `GET /api/machines/<name>`
  answers one with its detail: threads, disks, networks, processes and the
  last hour. An unpaired name answers `404`. Either read watches the
  machines it names for ten more seconds, over one channel per machine
  however many views ask; until the first live report, and without a
  request, the readings are the last minute report. Home stores none of
  them. It names the session and agent of each process one of its lines
  started. For a line it does not know yet it asks the machine's sessions, a
  bounded number for each report and those at work first, until all were
  asked; then it starts again after a growing pause. A session works on a
  machine while an agent's turn or the session's clone runs there, which its
  directory row names; a turn on another machine does not count. Home adds
  these sessions to the reason of a free or bursting machine. The bodies are
  `plakd-wire-types/src/machines.rs`. Native clients configured with
  `[machines.<name>]` in `config.toml` may also stream read-only `DirectSnapshot`
  frames directly from a runner's opt-in `[telemetry]` mTLS 1.3 listener over
  Tailscale or private LAN (chapter 04 §2.9), keyed authoritatively by
  `runner_id`, preserving host-reported `online` availability and
  `working_sessions`, skipping redundant `/api/machines/<name>` polls only while
  live direct detail is fresh, and falling back automatically to the host on
  disconnect, stall expiry, or in a browser under `connect-src 'self'`.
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
- **Projects.** `GET /api/projects` lists the stored projects.
  `PUT /api/projects/<id>` saves one whole under the id its client drew, and
  `DELETE` forgets it; both name the project's revision in `If-Match`, 0 to
  create, and answer `412` once it moved on and `428` without one. The bodies
  are those of `plakd_wire_types::projects`. A project holds a repository, at
  most one main folder per machine, a default profile and what it needs of a
  machine. No two projects share a repository or a folder. Home stores a
  new folder only after its machine confirmed that it is the main folder of
  a clone of that repository, so that machine must be online. A refused save
  answers `400`, `409` or `422` with a closed reason and a sentence. Deleting
  a project touches no file and no session.
- **Machine reads for projects.** `GET /api/runners/<name>/clones`,
  `POST /api/runners/<name>/folder` and
  `GET /api/runners/<name>/repositories` each send one `workspace.projects`
  read (chapter 01 section 8.4) as the directory listing does. An unpaired
  name answers `404`; otherwise the answer is `200` with what the machine
  said or which of refused, unsupported (its runner is too old) and
  unavailable it was. Home adds to each clone the project it could serve and
  keeps none of these answers.
- **Session reads.** `POST /api/sessions/<session>/<route>` serves the
  Files, Changes and Processes views of one session, `POST` only. Each body
  may name `node`, a child agent id; without it the read is of the root.
  The browser never names a runner or an absolute path: Home takes the
  runner and the workspace root and working directory from the session's
  directory row, a child's line from the session's Tree, and pins every
  request to them. Each read binds the paired runner as an instance of its
  own, sends one unkeyed `BuildRead` request or one line-table question
  (chapter 01 section 8.4) and closes the connection within the read's
  window; nothing is kept between reads. The routes, their JSON, bounds and
  windows are those of `plakd_wire_types::workspace_view`: `files/list`,
  `files/read`, `files/search`, `changes/status`, `changes/diff` and
  `processes`. A later `files/read` page echoes the first page's
  `revision`, and a file that changed meanwhile is refused
  `content_changed`. `changes/diff` echoes a status answer's repository,
  observation and entry unchanged; Home checks the echo, replaces
  `repository.workspace` with the session's root, and refuses `conflict`
  once the repository moved on. `processes` answers the jobs of the
  session's own lines, or the node's, from the runner's line table.

  A path is relative, with no `..` and no `.git` or `.jj` component. A
  listing, search or status that would pass its bound is cut and says so. A
  refusal answers `{error: "<code>"}` with the status that
  `WorkspaceReadError::status` assigns, never `200` or `403`. A path below
  `/api/sessions/` outside this grammar is a bare `404`.
- **Process stops.** The wire's `stop_processes {id, interrupt}` for the
  root and `stop_topology_node_processes {agent_id, id}` for a child, with
  `id` null for every process of the node, reach Home's `stopProcesses`.
  Home finds the node's lines through its Tree, every line of the session
  for the root, and asks each Line, or only the one `id` names, which must
  be among them, to stop its jobs. The Line owns the stop.
  For each job the stop ended, the Line sends its Tree one session notice that
  says the user stopped it and names its command, redacted and bounded as a
  process row's subject. The Line takes this only from the runner's terminal
  for the job, never from the stop's answer or a job the runner does not
  list. It queues the notice in the transaction that admits the turn the
  job's end wakes, ahead of that turn. A job that had already ended gets none.
  The Line stores that the user stopped processes until it has read their ends,
  also across a restart; a read that a stop overlaps does not count. Until then
  it keeps back the acknowledgement of a job whose end a turn took, for with it
  the runner forgets who stopped the job. It sends that after the notice, and
  again until the runner took it. No turn waits for either. While the Line's
  queue is paused a job's end wakes no turn: the next one that runs tells the
  model of it.

**Local workerd mode.** `local/run.sh` passes `local/local-auth.mjs` to ingress in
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

**Native host.** `plak-host` holds the exclusive `host.lock` for its state
directory. SQLite files use WAL mode: one for Home, one per Tree and two
per Line (line and protocol state, and the separate runtime session;
section 2.2). The host signals readiness and stopping
through `sd_notify` on Linux. Graceful drain stops admission,
closes `/wire` with `1012`, quiesces actors and runs `wal_checkpoint(TRUNCATE)`
before releasing storage. Only one build runs at a time: each actor store
migrates atomically in place from its format-cut floor to the write revision
in one step on open. Startup takes a pre-migration snapshot under
`<state>/backups/` before advancing the Home schema. A snapshot does not
authorize migration across a format cut.

**Cloudflare deploys.** `deploy.py` renders the Wrangler configuration from an
owner-private file outside the checkout, provisions the Worker secrets from
files, checks the rendered configuration with `check-config.py` and deploys
the built bundle. Deploys keep the platform's default
deferred Durable Object code updates; the tool has no immediate option, and
an immediate update is an incident action. Each Durable Object owns its
SQLite store exclusively, so additive SQLite store migrations advance in a
single deploy when an object activates on the new build. During a deferred
update existing objects keep running the old code while new instances start
with the new code, so cross-object messages tolerate additive optional fields
and non-additive protocol changes follow the two-phase revision rule of
section 4.8. Home storage revision 8 normalizes retired built-in Amp
`line_tools` keys in place from persisted `home_settings` rows while preserving
in-place schema compatibility from the cut floor (`OLDEST_REVISION = 6`), and
lines tolerate only those retired keys on internal `settingsAt` reads while
external settings writes stay strict; previously Amp-enabled live lines whose
frozen tool registry changed continue in place on a seeded successor root line
when quiescent (section 4.8), while non-quiescent lines fail closed without
replaying mutating tools and continue only on a new session.

**Revisions and rollback.** Floor-pinned additive SQLite store revisions
advance in one deploy on both shells; only non-additive cross-object
protocol changes require two-phase staging on Cloudflare (section 4.8).
Rolling code back below a written revision is refused by admission; a
rollback barrier is crossed only by restoring a pre-migration snapshot
(`plak-host restore`) on native or starting a fresh hosted home on
Cloudflare (section 2.5). Keep a copy of the settings document before
deploying a revision that is a rollback barrier.

**Generations.** Every object activation admits under a newer durable
generation and rebuilds from storage. Clients reconnect to a new host
generation without replaying unknown work; in-memory caches, sockets and
streams are never authority.

**Local workerd mode.** `local/run.sh` serves the same Worker bundle and
the same SQLite Durable Objects on one machine under the pinned `workerd`,
with no Cloudflare account and no Access setup. Its state directory keeps
each object's storage, so sessions, settings and history survive restarts
and rebuilds. One host serves a state directory at a time; a second
`run.sh` on the same directory is refused while the first runs. Back up the
state directory with `workerd` stopped. Model calls go through a local
`plak-gateway` over loopback HTTP with a caller key issued to this host;
without a gateway, lines refuse admission and the gateway read answers
`unconfigured`. The local Worker binds no home identity or edge key;
runner presence reads unknown and pairing answers `501`.

**Gateway first.** Upgrade the gateway before the host when the host needs
a newer gateway protocol (section 4.7). A host keeps working across a
gateway restart because lines retry their configure with backoff.

### 4.7 The credential gateway

`plak-gateway` serves the home's provider credentials to callers. It
relays inference and account exchanges and holds every credential, refresh
and compatibility consent. The service is `crates/hosting/plakd-gateway`.

**Files and serving.** `init` writes `gateway.toml` and creates the gateway
directory without opening credential state.
`serve` takes the exclusive holder lock before listening and publishes the
Unix address only after every configured listener binds. Its directory and
socket are private. Chapter 04 section 2.11 owns listener authentication,
source scopes and local administration; section 2.3 owns the state root.
The closed gateway configuration and defaults are owned by
`crates/hosting/plakd-gateway/src/server_config.rs`. Unknown keys refuse.
`status --dry-run` prints its paths without taking the holder lock.

**Protocol.** The service advertises gateway protocols 3 and 4 at
`GET /versions`, with its process instance, over the same credential store,
leases and binding facts (chapter 01 section 7.5). Callers negotiate the
highest common version. Hosted lines require the response journal of v3.
Logins for a caller require v4.
The gateway relays at most one upstream exchange per relay request or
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
flags. A caller key is scoped to source networks and to relay, admin and
login account sets. A build that does not know a stored scope refuses the
registry and does not start, so an operator takes `login` away
(`caller login <id> --off`) before a downgrade past v4. A revoked caller
keeps no `login`, and a v3 caller list omits it. The gateway applies a change
of `login` to the scopes it holds, so concurrent changes do not undo each
other. Audit records bounded metadata, never headers, bodies,
queries, keys, tokens or pastes (chapter 04 section 2.11); a hosted
line's relays carry an untrusted label naming its tree and agent, which
the relay's audit line records. Local
upstream-failure details describe wire version, request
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
permit, credential and pin checks on every exchange. Chapter 01 section 13.1
governs upstream connections. Credential probes use
pinned authenticated `GET` relays
(`crates/plakous/src/gateway/credential_probe.rs`); they never open a
session, fall back to a public or cached catalog, or dispatch inference.

**Hosted callers.** Lines reach the gateway over the `GATEWAY` binding with
the `GATEWAY_KEY` caller key, using gateway protocol v3 or v4. A Workers VPC
binding carries the same HTTP account and relay exchanges (chapter 04
section 2.11); once its single TCP listener is on loopback, that gateway
cannot also serve remote callers over TCP. A bound VPC caller cannot infer
a listener gap from a failed fetch; only a marked busy reply on read-only
facts or version discovery enters its preparation wait. Neither wait
restarts a relayed request.

**Shared Codex and SuperGrok catalogs.** Home keeps, in memory only, the
non-secret Codex or SuperGrok catalog document a line read live, keyed by
catalog kind, gateway account, account binding, login selection and catalog
revision, until its catalog window ends, bounded in count and size. A line
configuring a Codex or SuperGrok route (a new session, a reopen or a
spawned child) asks Home only while the gateway facts show the login Ready
with current consent, and adopts the document only after its own due
refresh shows the same account and selection Ready (for SuperGrok, also the same credential authority), inside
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

**Logins.** `POST /api/gateway/sign-in/{offer,start,complete,poll,cancel}`
relay a browser principal's login to a Codex, Claude or Grok account to a v4
gateway that gave the host the `login` scope for it. DTOs, refusals and states
are in `crates/hosting/plakd-wire-types/src/sign_in.rs`; a refusal is `422`
with its code, and one for want of the scope names the caller to permit.
`offer` returns the compatibility notice the user accepts by starting, `start`
records that acceptance, whatever becomes of the login, and returns
the provider's page, the short code where there is one, the time left and an
attempt. Chapter 04 section 3.6 owns what the attempt binds. An attempt of
another user, a changed or an expired one is `unknown`, as is a login the
gateway no longer knows; a client never shows `unknown` or a lost answer as a
failure. Home stores the account of a login it opened and a hash of its
attempt, never the attempt, and asks the gateway on a timer until that login is
over
(`crates/hosting/plakd-core/src/hosted/cloud/home/actor/sign_in.rs`), because
a device-code login ends without a client. It sends one `sign_in` frame per
login that succeeded or may have to each socket whose Hello names `sign_ins`,
and none for a login it does not watch.
One may have when the gateway does not know its outcome, tells nothing of it,
as after the scope was withdrawn or a restart, or does not answer until the
watch ends.
Once a login is over, however it ended, because opening it already accepted
the notice, Home also has each line whose work on that account has not started
try at once. A session's directory row names those lines, the sub-agents' too
(`unstarted`). Home forgets the login only after that, so a restart in between
wakes them again, and it waits for no line longer than a few seconds. A line
that it could not reach, and one that waits for a login made at the gateway,
starts with its next try.

### 4.8 The hosted host

Both shells drive the same `plakd-core` transitions and facade driver.
Home, Tree and Line persist exclusively in SQLite, never Durable Object KV.
The stores in section 2.2 define the admission floors for the SQLite-only
format cut. The credential gateway and runners stay on owner machines.

- **Objects.** One **Home** object holds the
  stable home identity and home-wide state. One **Tree** object per root
  tree owns that tree's tree store and product rows. One **Line** object per
  agent line, named `line:<line id>` where the line id is the genesis branch
  of the tree's create operation, owns that line's runtime session store and
  drives its turns. The **RunnerLink** relay, in a separate Worker on
  Cloudflare and in process on native, carries edge runner traffic only
  (chapter 04 section 2.9). No object reads or writes another object's storage.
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
  the projector reads they need, bounded per message. The page with a turn's
  terminal can carry the reply that the turn left unfinished (section 2.6).
  Live text goes straight to Home as latest-wins batches, coalesced in time
  and bytes, with
  the rest when the turn settles. So does a model request's wait for a slot
  in its account's request budget, in its own revision sequence: Home keeps
  each line's latest wait and sends an attachment of that turn
  `model_request_queued`, then `model_request_started` once the dispatch or
  response starts, so a waiting turn never reads as thinking.
  A line sends each change of its queue too, and Home keeps the latest of a
  bounded number of lines. An attachment records the place of the queue it
  was shown, so an older one never replaces it. Home reads the line when a
  client attaches, for a queue it no longer holds, and when a queue comes
  while it holds none of that line, as that one can be late. While it reads a
  line it never drops that line's queue, so a slow answer cannot replace a
  newer one.
  What the turn does now goes the same way, in a third sequence and at most
  ten times a second (chapter 03 section 16).
  A baseline sent to a root's attachment during a reply, for the attach, a
  commit or a resync, carries the reply streamed so far, and later text goes
  on from there. Batches can be lost or overtake each other: a Line marks the
  one that starts a response, and Home sends only text it holds from that
  start on. What follows a gap waits for the missing batch, or for the saved
  reply. Live text names the feed position its response started from,
  so a baseline that already holds the saved reply leaves the live one out.
  A commit brings an attachment a new baseline only when it moved the
  attached agent's own transcript, turn, notices or binding.
- **Revisions.** Home, Tree and Line each pin an oldest supported storage
  revision (the format-cut floor) in their store code. Because each object
  owns its SQLite store exclusively on both native and Cloudflare shells,
  additive SQLite schema revisions advance in a single deploy across a
  release series: admission validates the catalog at its stored revision,
  runs each incremental migration step in order through the write revision,
  validates the resulting catalog and advances the admission row atomically
  in one transaction. Any failure rolls back the transaction without
  altering the stored revision or generation. Storage admission MUST refuse
  revisions newer than the build reads without writing, MUST NOT lower a
  written revision, and MUST refuse revisions below the pinned floor
  unchanged, naming the stored revision and the oldest it reads. Internal
  actor-to-actor RPC payloads ignore unknown additive optional fields so
  older and newer objects interoperate during Cloudflare deferred updates.
  Non-additive cross-object protocol changes (new required fields, new
  control variants or a new wire revision) change revision in two phases on
  Cloudflare: code that introduces revision N+1 reads N and N+1 (including
  every message and reply a build writing N+1 produces) while writing N, and
  a later deploy raises the write revision to N+1; a receiver answers a
  message it cannot decode, and that uses the message up. A receiver refuses
  a revision newer than it reads without writing, and the sender retries
  later. Per stream, new messages clamp the revision the receiver admitted
  in its last receipt to the local range from the previous revision to the
  write revision, defaulting to the previous revision until the first
  receipt. A receipt advertises the highest revision the receiver reads.
  Already committed messages do not change revision; settle in-flight
  messages and receipts before retiring their wire revision. A declared
  format cut with no live Home, Tree or Line below the new floor may raise
  the oldest supported revision and write revision in one deploy. A refused
  Tree or Line answers every delivery fenced, lets its session be deleted
  and erases its storage on `forget`; its alarm does nothing and does not
  re-arm, except that a refused Tree whose session was deleted before the
  deploy erases itself in its alarm. A refused Tree does not read its lines:
  its delete does not wait for an active turn, and `forget` erases only the
  Tree, so its lines' storage and any runner copies and pins stay. A refused
  Home serves nothing and logs its refusal.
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
  is released only after it stays idle for a warm window, the deployment's
  `LINE_WARM_MS` on Workers (`plakd_core::line::ops`) or `line_warm_ms`
  on native. Each call or wake restarts the timer. A follow-up turn in the
  window skips configuring and opening the session; closing frees it at
  once. Its runner channel is
  released on its own schedule; its next turn starts at once and binds
  again as the same host instance beside it, its runner calls waiting for
  that bind. While the runner has no free channel the turn still starts,
  and its runner calls wait for one on the same short pace until it frees or
  their call is cancelled. A spawned child is released at once.
- **Providers.** Line objects call the credential gateway (section 4.7).
  Admission fails closed without the gateway key. A reset after possible
  dispatch reattaches or settles as `OutcomeUnknown` under chapter 01 section
  5.5 and never redispatches.
- **Runners.** A line whose node places it on a runner registers the
  coding packs (section 6.3). Each runner operation a tool call makes is a
  keyed effect on that runner, journaled by call, attempt and verb in the
  line's storage before it is sent and answered from the journal afterwards; a retried or reset call replays its key and gets the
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
  templates Streamable HTTP MCP servers and tool exposure; a home
  whose settings carry none uses the shell's deployment configuration
  (chapter 07 section 3.5). A template named in neither gets no line tools.
  The document names bearer secrets, never their values;
  Home refuses a table that names an unknown template or server or carries
  a literal `Authorization` header. Workers reach a server over its named
  service binding or Fetch to its HTTPS URL. Native uses the operator MCP
  transport (chapter 04 section 2.8). A server may restrict tools by
  allowlist; its tools register as
  `mcp__<server>__<tool>`. Home keeps each server's `tools/list` listing,
  keyed by a digest of the server's definition, fresh for a bounded time
  and forgotten when settings are saved
  (`crates/hosting/plakd-core/src/hosted/cloud/home/mcp.rs`): a line builds
  the tools from it without contacting the server and refreshes a stale one
  in the background, and lists a server without one live, all such servers
  at once. A server that cannot be listed is recorded degraded and left out
  of that line; it never holds up the line or another server. A missing
  server or secret refuses the activation. A template's composition
  (section 6.5) gives a line in-process Code Mode cells that run inside the
  object's Wasm under heap, fuel, output and running-time bounds, yield
  between fuel slices so a stop reaches them, and call every other tool the
  line has. No line is offered `code_js` or `code_py` cells. A cell waiting
  on nested calls exists only as suspended bytes in the line's storage and is
  restored when the calls answer. The cell session's rows outlive an
  activation: a later `wait` restores a cell an evicted activation left,
  and the next admission removes any other row. Nested calls are admitted
  under the line's tool policy, each under its own call id derived from the
  calling call, the cell and the request ordinal (chapter 01 section 9.1).
  A fenced child's tier admits the Code Mode tools by their registered ids
  (`plak.hosted.code-mode.*`) and fences each nested call as a direct call
  of the same tool: a call through the route's projection under its
  canonical tool. A nested runner call carries the calling call's claim,
  and the line's runner journal keys it by its derived id, so a cell
  restored after a reset sends it again and gets the recorded answer; that
  resend is only looked up, so a call whose row the journal has since
  pruned is reported unknown and not sent: a nested command never runs
  twice. After a restart, only the answer of an edit across very many files
  can be reported as not kept, because reads are never journaled and every
  other keyed answer is small. A Code Mode line's cells call `image_gen` as
  section 6.5 says. The deployment
  variable `CODE_MODE_HEAP_MIB`, a JSON object with `javascript` and
  `python` keys in MiB, sets the heap bound of each JavaScript cell and
  each Python session of a Code Mode line; the defaults fit Cloudflare's
  isolate, and a self-hosted workerd may raise them. The defaults, range
  and keys are owned by `plakd_core::hosted::cloud::line::cell_heap`; a
  value that is not such an object, or a bound outside that range, refuses
  every line, and a bound that is omitted or `null` keeps its default. The
  frozen registry must match on reopen, so a line whose tools, harness plan
  or prompt reconstruction changed refuses exact reopen (`IncompatibleBuild`,
  for example `reconstruction: harness plan`): one whose cells' nested tools
  changed, one whose optional tool pack changed, and one whose session froze
  `code_js`. When that refusal hits a **quiescent** root line on the same
  underlying provider account binding (strictly verified at the persisted
  checkpoint via `export_hosted_line`: `RuntimeLifecycle::Quiescent` with no
  unsettled background processes, after settling any turn whose terminal fact
  was already committed, and matching the current gateway account binding),
  the line asks its tree to continue the session in place on a fresh successor
  root line seeded from its exported portable history under the current
  build's harness plan and tools, reusing the same session ID, tree,
  transcript cursor, pinned composition/MCP listings and unstarted queue
  (dropping any prompt already marked withdrawn), posting one info notice
  (`plakd: continued session on updated build`) and retiring the old line.
  Adopted turns on the successor line stay fenced behind a paused drain until
  the tree receives the successor's genesis and commits the root switch (then
  releasing runnable turns via additive fields on `LineControl::Release`), so
  a successor never runs tools before the switch commits and mixed-version
  rollouts add zero new cross-object enum variants and never permanently mark
  a quiescent line unrecoverable on a rejected hold. Both an
  incoming prompt and `Recover` on a quiescent root line already held in
  `recovery_required` from a prior incompatible-build refusal trigger the same
  authoritative quiescent export check, account-binding check, and in-place
  re-seeding. A non-quiescent mid-turn checkpoint (`Working` recovery),
  unsettled background processes, an unreadable runtime epoch or a spawned
  child NEVER re-seeds and NEVER replays a mutating tool: it fails closed as
  unrecoverable and omits (and clears obsolete) `recover_session` remedies so
  the operator is directed to start a new session rather than trapped in a
  dead-end recover loop.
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
repository-only `plak-client` crate, and no terminal or web UI. On `/wire`,
`plak` has the same authority as a browser principal. Diagnostics, export,
import, `export-all` and `import-all` use the separate owner credential
(`--admin-file`) on admin routes. `export-all` stages owner settings and
portable exports of settled sessions (including archived sessions unless
`--active-only` is set; refusing busy sessions unless `--skip-busy` is set)
behind a checksummed `manifest.json`; `import-all` verifies every checksum
offline (`--dry-run` plans without contacting a host), pushes settings unless
`--skip-settings` is set (requiring `--overwrite-settings` when the target
already has settings, or `--preserve-principals` to keep the target host's
current `principals` under `If-Match` CAS while updating the rest of its
settings), imports each session through `/admin/import` (or
`/admin/import/adopt` with `--adopt` for cross-home migration), and reapplies
title and archive metadata over wire protocol 14. `plak import --adopt` uses
`/admin/import/adopt` for a single export document, and `plak settings put
--preserve-principals` (also `plak-host settings push --preserve-principals`)
keeps the target host's existing `principals` while replacing the rest of the
settings document under `If-Match` compare-and-swap.
A session whose import is pending (section 3.1) gets neither, and the command
reports its tree and an unknown outcome. `plak mcp` serves the same client
surface over stdio as eight bounded MCP tools (`bin/plak/src/mcp.rs`), reusing
wire protocol 14 and the session-read routes without holding session state or
replaying prompts. Other clients are maintained
independently and speak wire protocol 14 (section 4.4); a deployment may serve an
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
together, and publish idle and clear busy on every exit. `NoticeScope`, in
the same transcript file, classifies every notice.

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
(`crates/hosting/plakd-core/src/hosted/child_prompts.rs`) own the renders;
the coding matrix test checks them structurally (chapter 05 section 2.5).

### 6.1 The composition of a first turn

A first turn is built in one fixed order, and each layer has one owner:

1. **The dialect costume** (section 6.4), where the enrolled envelope has
   one. Only Claude OAuth carries a model-visible costume block.
2. **The base instruction**, owned by the facade's prompt module
   (`crates/plakous/src/prompt_impl/bases/mod.rs`): one Plak base on every
   route and composition, then the three Code Mode lines of a
   `code-mode-js` or `code-mode-py` node, then the file-tools line, which
   names only the compiled `read`, `edit` and `write` (section 6.2.1).
3. **The identity tail**, owned by the facade's prompt module: workspace
   root, cwd, OS, `You are {model}.`, the current-turn-wins sentence, the
   selected reasoning effort where the profile names one, the execution
   sentence and the commit rule.
4. **The agreement paragraphs** the node's compiled tools and host facts
   earn: topology, completion channel, assignment, background processes and
   untrusted tool data. The facade's prompt module owns the paragraphs; the
   tools that earn them belong to their own packs.
5. **Enrolled `AGENTS.md`**, identified separately as a context source.
6. **The skills listing**, one context source (`plak.skills.v1`) after the
   `AGENTS.md` files, only when skills were found (section 6.1.1).
7. **The user or assignment message.**

Items 5 and 6 come last so the prefix before them stays cache-stable
across workspaces. A hosted line enrolls the `AGENTS.md` files and project
skills it discovered on its runner when the line was first configured.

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
compaction keep the sealed listing. Files themselves are reread on use. No
route presents a `Skill` tool: the listing's one reader line names the
compiled `read`, as `read` on Direct, `await tools.read({path})` in a
JavaScript cell and `await read(path=...)` in a Python cell. A hosted line
discovers project skills only, freezes the listing with the Direct reader
line, and presents it with the reader its composition compiles.

### 6.2 The identity tail and the working agreements

Every provider and composition uses the same [identity templates](../../crates/plakous/src/prompt_impl/identity.rs),
including after rebind. The current turn identifies the model; earlier
messages are history. Render only the resolved profile's explicit reasoning
effort, preserving a token budget as a budget.

Use the node's resolved workspace root and working directory and the
execution runner's OS, never the prompt renderer's OS. Children on the same
runner share its OS tag. Use `unknown` for an unrecorded OS and `/` for both
paths without a runner. Rendering adds no separate binding input.

After the base, state once that tools run directly and calls do not pause
for approval by default (§3.2). Require reading commands before execution
and an explicit user request to commit or push. Only the containment
descriptor establishes containment.

The base instruction carries the working agreements on every route: work
from tool results and do not claim an effect finished unless the result
shows it; stay inside the asked scope; follow project instruction files;
use only the presented tools with the parameters their schemas name, and
independent calls may run together; do not retry a deterministic invalid
call with identical arguments, and inspect the state before retrying an
ambiguous failure that may have changed something; local reversible work
may proceed, but hard-to-reverse or shared effects -- force-push, history
rewrite, broad deletes, dropping data -- need an explicit user ask.

The identity tail and the agreement paragraphs name no integration.

Agreement contributions are conditional on the tools the node compiled and
the host facts:

- The **topology paragraph** renders only when `spawn_agent` and
  `wait_agents` compiled for that node, so a leaf and a single-agent root
  carry no topology text. It tells a spawner that children share its
  checkout and to give concurrent writers file-disjoint work, run them in
  sequence or isolate them with `workspace=fork`.
- The **completion-channel paragraph** follows the node's `host_wakes`
  fact (`ProductAgreementPack::with_host_wake`): true when the node's host
  starts a new turn on the node's tracked work (chapter 03 section 5.2).
  With it a root may end its turn while children run, their results and
  questions arriving in escaped `<child_message>` blocks with the next turn;
  a hub (`spawn_agent` and `submit_result`) may end its turn while children
  run and must not `submit_result` before every child it started has
  reported; both use the presented await only when they need a result to
  continue the turn. Without it every spawner is told to await results
  before ending the turn. The await is `wait_agents`.
- The **assignment paragraph** renders when `submit_result` compiled: the
  turn's outcome is `submit_result` under the assignment schema, and
  assistant text is not a result. Where the host wakes the node it adds
  that ending a turn to wait is not a result.
- The **process paragraph** renders when `process_wait` compiled and
  follows the same host fact (section 6.3, processes and waits).

#### 6.2.1 The base instruction

Every route and composition carries the one Plak base
(`PLAK_BASE_INSTRUCTIONS`). Providers differ only mechanically: wire
protocol, cache keys, the Claude OAuth identity blocks (section 6.4) and how
`exec` takes its source (section 6.5); none of that is prose. The lines
after the base derive from compiled facts, so they never name a tool the
node cannot call: the three Code Mode lines only for a Code Mode node, the
file-tools line only for the file tools that compiled, and the agreement
paragraphs only for the tools and host facts that earn them. The settings
document's `prompts.variant` selects nothing. Exact
resume keeps recorded instructions.

### 6.3 The coding packs and how they lower

The facade's coding packs (`crates/plakous/src/packs/`) present one core
on every route: `read`, `edit`, `write`, `bash`, `process_wait` and
`process_stop`. `read`, `edit` and `write` are canonical tools presented
under their own names; the three process tools lower to the canonical
process-session operations. Each tool's name, schema, effect and output
contract live on its definition, and the prompt lines and Code Mode
declarations derive from it. A `read_only` node compiles
without `edit` and `write` (`CodingRole::ReadOnly`), so neither its Direct
catalog nor its cells offer them; the occupancy fence still denies them.
A hosted line on a runner registers the coding packs; its other tools
(topology, MCP, Code Mode, history, retrieval, `fetch_url` and `image_gen`)
are presented under their canonical names.

**File mutation.** `edit` and `write` return text listing every changed
relative path in lexical order as A, M or D plus a JSON-quoted path,
preflighted before mutation. `write` needs no earlier
read: it records the file's current content and refuses only when the file
changes while the write is prepared, or when the file is binary. `edit`
replaces exact text that occurs once, or every occurrence with
`replace_all`. Paths are relative to the workspace root or absolute under
it; a path that escapes the root is refused. Ambiguous publication is
recovery-required, not success. This guard does not sandbox shell.

**Images and reads.** `read` returns a page of a text file, or a PNG, JPEG,
GIF or WebP image; there is no separate image tool. An image reaches the
model only on a route whose model takes image input, and is refused rather
than returned as text elsewhere; in a cell, `tools.read` resolves to the
page text or the image, and `image()` shows the image. Apply the workspace
file bound before sniffing. Keep fitting valid image bytes, convert the
first GIF frame and downscale oversized images; reject malformed input. A
hosted line reads an image from its runner in `workspace.read` slices under
the workspace file bound and decodes it in the isolate (chapter 01 section
8.2) within the line's decode limits (`TOOL_IMAGE_DECODE` in
`plakd-cloudflare`); a larger image is refused with its size and the limit.
A cell's images reach the model only on a route whose model takes image
input; elsewhere they are omitted with a count.

**Output bounds.** Claude requests the lesser of the admitted output and
the row default; SuperGrok applies the product ceiling; Codex OAuth sends no
request bound. A truncated Messages call or unfinished Responses call cannot
run a tool (chapter 01 sections 6.3, 10.2 and 13.1).

**Processes and waits.** Describe the actual shell, workspace, observation
deadline, tool names, omitted output and nonzero exits. A start yield hint
is clamped to its presented range and never kills the job. Wait yields on
steer and consumes only terminal notices. Exact reopen of a session sealed
with earlier process schemas reconstructs those schemas and admits them only
when the reconstruction reproduces the recorded projection. `bash` with a
`timeout` of `0` starts the command in the background; the await is
`process_wait`. Nodes whose host wakes them end a turn when
just waiting; completion wakes them. Wait in-turn only when needed to
continue. No role sleep-polls.

**Optional tools.** Bind requested optional tools before topology attach;
an unsupported, unqualified or unimplemented one refuses with tool, route
and remedy and is never silently omitted. MCP is server-owned, mutating
unless its listing hints read-only (chapter 01 section 8.5),
nested-eligible and exclusive per server. The optional packs (`sessions`,
`web`, `image`) and each MCP server (`mcp:<server>`) are deferred by
default: the line's prompt names each deferred namespace once with its
count, and the model reaches them through `tool_search` and `tool_call`, or
in Code Mode through `tools.search` and `tools.call` inside `exec`; a
template's or server's `exposure` of `eager` presents them directly. A line
records whether it defers at its first configure and keeps that for life;
a line created before deferral keeps every tool presented. A bound MCP tool,
presented or deferred, earns the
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
  host install Plak's client identity at start (chapter 01 section 12).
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
routes send no subscription identity, and the OpenAI API route sends
`prompt_cache_key` from the session's cache affinity. OpenRouter sends no
costume.

### 6.5 Composition presentations

The composition selector is closed: `direct`, `plakous-default`,
`code-mode-js` and `code-mode-py`. Every template names one; a profile's
`root_composition` overrides the root's, and its omission keeps the root
template's (chapter 07 section 3).
Settings, stored records and export documents refuse every other token,
including the retired PTC and SDK names
(`crates/hosting/plakd-wire-types/src/selection.rs`).
Direct exposes the tools as functions. Code Mode exposes exactly `exec` and
`wait`, with no direct call to nested names, on either runtime: JavaScript
cells on djs or Python cells on micro-monty. How `exec` takes its source is
a wire switch, not a presentation: on the Codex and OpenAI API Responses
wires it is a custom tool on raw source under a Lark grammar, with an
optional `// @exec:` pragma in JavaScript; everywhere else it takes a JSON
object with a `code` field. The cells, catalog and declarations are the
same either way.

The hosted host binds Direct, `code-mode-js` and `code-mode-py` on every
row (section 4.1). A Codex row's tool mode is its account's live catalog
row, from the one catalog read the line's configure also configures its
route from. For routes without an authenticated catalog, `api_row_mode`
selects `CodeModeOnly` for an `openai` model recognized by
`OpenAiPlatformModelFacts::from_model_id` and Direct otherwise.
`plakous-default` binds `code-mode-js` on a `CodeModeOnly`
row and Direct otherwise; on `openai-compat`, which accepts only `direct` or
`plakous-default`, it binds Direct.
A line records the composition it first resolves and binds that record for
its life, so a catalog, settings or build change never changes a live
line's tools; a line whose session predates the record keeps Direct. A line
binds its template at the settings revision its tree was created under.
The profile's `root_composition` can override the root template's composition
unless the request names its own root template. A child's composition is its
own template's. A Code Mode line presents only its cells' `exec` and `wait`
(`plakous::codemode`, chapter 01 section 9.1) and registers every other tool
it has, the runner coding tools among them, as the cells' nested catalog,
which `exec`'s description declares. Each nested tool's declared result
derives from its output contract: a text result is a `string`, a structured
result the object it holds, and model content a `string` or an image.
`tools.read` therefore resolves to a plain string for a text page, never
JSON to parse. A Python catalog's tool count is bounded
(`crates/plakous/src/codemode/python.rs`), and two tool names that map to
one Python identifier refuse the line with both names. A Codex
model's catalog row admits the Direct presentation when the route
configures: `direct` and `code_mode_only` rows admit it, a `code_mode` row
refuses it, and only a `code_mode_only` row or a Direct row admits exactly
`exec` and `wait`.
A cell calls the topology and MCP tools by their own names and gets their
results as values, and calls the coding tools through their projection: the
process tools resolve to their result objects and `read` to its text or
image. `image_gen` gives the cell its text, and is never sent again after a
reset, since its effect is not replay-safe. The cells' session and nested
calls behave as section 4.8 says, and a cell outlives the call that started
it: the model observes it with `wait` in a later call or turn. A topology
call such a cell makes belongs to the turn driving the cell, and its receipt
follows chapter 03 section 4.4.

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
base, Code Mode and product instruction text plus the compact `tools[]`
JSON. It
excludes enrolled `AGENTS.md`, the skills listing and the user or assignment
message. Token figures are UTF-8 bytes divided by four; the workspace
carries no tiktoken-compatible tokenizer.

Two footprint budgets are normative, in approximate tokens, over the
harness environment:

- a **basic single node** -- a single-agent root, with no orchestration
  tools -- MUST stay under **4,000**;
- the **fullest surface** -- a tree root or a nested parent, and a leaf
  child -- MUST stay at or under **8,000**.

The coding matrix test (`crates/plakous/src/coding/tests.rs`) also holds
the base instruction and the Direct coding core, the base plus the six
coding tools' descriptions and schemas, within the token budgets it
declares, on every protocol, composition and role.
Mutation descriptions are part of compiled tool identities; exact reopen
adopts persisted tool semantics and refuses a mismatched projection or
explicit harness plan (chapter 01 section 5.4). Chapter 05 section 2.5 owns
how a gate applies these budgets. A wording change that would exceed a budget
does not ship.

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
and their sum. Usage that changes without a new baseline is sent alone, at
the pace of the agent tree (chapter 03 section 16). A cost summed over fewer
turns than the ledger counts is a lower bound. The ledger is presentation
like the events.

Each agent's entry also has `last_turn`, the timing of that session's last
finished turn: when its line took the prompt, waited for a runner channel or
a configure retry and configured, and each model request's start, account
slot wait, first output and end, each tool call's start and end, and the
terminal's commit, in Unix milliseconds. The `configured` mark's detail is
`warm` when the line's session was already open, else each setup span the
line waited on, in order and in milliseconds. The line notes them in
memory as its runtime publishes the turn's events and sends them on the facts
page that carries the turn's terminal; the tree keeps the last in the
session's view state, replaced by each timed terminal and cleared on a fork.
A turn keeps a bounded number of marks, its first ones and the latest, and
counts those it dropped (`TurnTiming` in
`crates/hosting/plakd-wire-types/src/v14/usage.rs`). A line that restarts
during a turn times it from that activation,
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
omitted. The gateway sends a reset as an RFC 3339 instant. Observation and
reset times are read against the operator's own clock: show them in the
local offset, a reset's wall-clock time before its day, and in UTC labelled
as UTC when the offset cannot be determined. A named account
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
before dispatch (chapter 04 section 3.3). A non-cancellation transport error,
a complete 408, 429 or 5xx response, or a 2xx that fails validation before
rotation restores readiness unless the account changed. If a provider returns
a rotated refresh grant and secondary validation fails, the gateway quarantines
the credential rather than restoring the superseded grant. Other ambiguous
outcomes also quarantine the credential. Codex and Claude require login;
SuperGrok may reclaim it with a new claim. Never replay an ambiguous
request.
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
local host's sessions cannot reach a runner. User skills, approvals,
reload and operator terminals are not served, and after creation only the
root's account can be changed (section 4.4.1).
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

**SuperGrok publishes no plan or tier on its billing route,** so its usage
block carries no account line unless the billing body itself carries a
tier.

**Interrupt latency inside a composition cell is unmeasured.** A cell stops
at its next fuel slice, but no live measurement of cancel latency on a
running cell exists.
