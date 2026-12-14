# Orchestration

`plakd-core` owns hosted orchestration and the tree store; the workspace
operations it drives live in `plakd-runner`. Tree and product session records share the product store (section 14).
The `plakd` shell supplies product policy, configuration, credentials and
wire presentation. The hosted root and children use the shared runtime
through the `plakous` facade: its `agent` and `sessions` modules supply the
agent, turn and session ports, and `runtime` supplies task scheduling.
Plakous owns no topology. Spawn is a clean create with a distinct driver,
canonical history, checkpoint, locator, provider binding and terminal
authority; it never copies a conversation.

## 1. Templates and the working set

A template is one flat, user-authored TOML file named by its stem. A trusted
project overrides the home by name; an untrusted project contributes no
templates or roster. A stem starts with a lowercase ASCII letter and
continues with lowercase letters, digits or hyphens, within the code-owned
length bound and reserved names. Templates are not authored by config set.
See [chapter 07](07-config-reference.md#4-agentsnametoml) for template fields
and reference checks and its named-load-error section for obsolete fields.
Refuse inline agent sections, roster-class keys, global child-spawn switches
and the obsolete template spawn flag; they do not grant capabilities.
Template accounts name kinds or accepted aliases, never named slots; the
session supplies the exact slot (section 2.1). Every reachable template has a
description, every spawn reference resolves, menus have no duplicates, and
cycles are allowed within the depth ceiling.

The root's menu is the working set, not its template's own spawn list. A
child uses its own frozen spawn list minus itself. An empty working set is an
ordinary single-agent root: even with subagents enabled there is no spawn
tool, topology paragraph or delegation sentence. Omitted or empty `spawns`
makes a child a leaf; `may_adopt` requires another spawnable template. Only
the spawning model routes by card; the host does not classify, route or
learn. [Built-in roster defaults](07-config-reference.md#8-shipped-presets)
use one level; deeper delegation needs both reachable templates and depth.

### 1.1 The template card

The spawn description renders the caller's one delegation sentence, a blank
line, a header and one card per eligible template. Treat an explicit
delegation request as a request to actually spawn, not merely say that
delegation will happen. Explicit delegation requires a request for
delegation, sub-agents or parallel work. Requests for depth, thoroughness or
research do not count; proactive delegation permits independent work and
keeps small or sequential work local. The root's frozen policy is the
fallback. Cards include the description and compile the tier ceiling, menu
and adoption flag. Include cost only as the user-supplied static label, model
only with `show_model`, and nonempty optional tool names verbatim in template
order. Do not show remaining depth, observed duration or any other telemetry.

### 1.2 The tree epoch

Genesis freezes the working set's transitive closure and template bodies,
plus the root template body. The root template has a child card only when
reachable, and an explicit root bind never rewrites that card. Frozen lists
and the canonical tool and MCP tables they reach, including the root's, enter
the digest; unrelated tables do not. Bind never reads their live
replacements. Spawn, card rendering and binding all take authority from that
same digested roster. Every effective orchestration bound, including the
fixed cell budget, is part of epoch authority. Only the home controls
orchestration settings; project overrides warn and project writes refuse
(chapter 07).

Creation can freeze write-once root template/working-set names and the
selected tuple without freezing bodies. The shared roster source receives
each session's saved root profile with its root binding. The roster, root
tools and genesis resolve those names through that session's trusted
workspace selection configuration, never another session's roster or a
mutable global profile; missing names refuse. Unspecified names
select the home-default path and fill the profile once. Remote paths never
cause host-side project discovery. Embedded NewSession selects the home
default without a payload. A new API or native root acquires its reserved
topology, not the source's hub.

The caller's epoch owns spawn authority, review-evidence policy and cell
budget. A child inherits the caller's epoch at spawn and keeps its own card,
tool tables, tier, turn and transient-resume bounds and mint hook for bind,
reopen and followup. Its card sets composition; omission pins FollowCatalog,
not the parent's composition. The saved parent composition matters only for
an untemplated bind. The root follows the current epoch for its bind, profile
and per-prompt attempt bound; housekeeping uses that epoch (with the section
6.7 age override). Open verifies all retained digests and refuses missing
epoch references. A frozen card can place a child, not the root, on a runner;
an absent runner field adds no encoding or digest input.

Configuration edits do not rewrite epochs on restart or reload. New sessions
and explicit profile switches take new settings. Explicit rebind may carry
committed session-owned named JSON state with unchanged-binding replay
validation. Startup/open settle existing carry intents under their saved
identity without root fallback; a terminal launch does not create one.
Nonterminal persisted children refuse carry even without a root face. The
post-reload comparison uses effective settings and all template fields,
including default changes and clamped bounds; compare tool tables as TOML.
The comparison excludes only the stored digest, template digest and bind
hints. Exact reopen continues when those are the only changes. Compare with
the epoch the previous build actually kept. Unreadable configuration/tree
skips apply with notice, and a cross-state import is not carried twice. After
canonical carry creation, an incomplete publication keeps and selects the
successor with a repair notice; it never authorizes a second carry.

An append keeps genesis and prunes unreferenced successor epochs, then moves
the root alone without lifting an admission stop. It refuses a root spawn
mid-reservation, an invalid digest or too many referenced epochs. A child
spawn does not block it. Finished and closed rows still pin their epoch until
removed; the bound's remedy is a new session, not closing them. At most eight
epochs can be referenced simultaneously. A quiescent roster apply replaces a
root-only current epoch; otherwise append. Switch now preserves live
descendants and commits the workflow with exact pending epoch bytes before
runtime publication. The new root compiles against a detached copy with that
epoch appended. Its feed fact publishes the product successor, root head and
append and removes the pending record in one custody-fenced transaction
(section 14.3). A tuple-only Switch moves the root binding as a line-head
view, even with live descendants. A quiescent model rebind that appends on
the same tree keeps its working set, cards, bounds, tool tables, account
roster and root template, and changes only the root's account, model and
effort. It never rereads the home roster.

Profile Fork now opens a separate tree seeded by the requested profile,
leaves the source's checkpoint, epoch and children untouched, and refuses
live descendants. Only explicit Set as default changes the home default.
Before a plain fork or fork-then-compact dispatches the runtime fork, save
the seed through the tree store. Key it by the fork's session id and name its
root agent the same. Use the source's current epoch bytes as genesis and
record the exact source node, line, branch and epoch. No other nodes, mail,
candidates, operations, workspaces or epochs travel. Compile on the detached
seed; attach then takes custody. Job inheritance follows chapter 01 section
5.6. Refuse a live descendant or spawn mid-mint; a treeless source leaves
genesis to attach. If the runtime build fails, the fork is interrupted
before dispatch, or the runtime refuses it outright, remove the seed by
revision CAS. Seed save and deletion each take custody. On open, withdraw an
unsettled fork request (chapter 02 section 2.6), then remove only an
unpublished root-only fork seed or its custody-only
reservation, never a seed with a product record. Follow a predecessor's tree
only while the product record still refers to its node; a record that owns a
new root resolves its own tree.

Freeze the set of admitted card accounts and the subset barred from native
PTC. Both sets enter the epoch digest; changing either needs a successor
epoch. If there are no named child references, the sets and digest bytes are
unchanged. Product binding and binder-less JSONL use the same membership
checks; per-model admission stays at the product boundary. The tree checks
frozen membership only: it classifies by kind and keeps the full named
reference. It never parses provider names, admits unenrolled siblings or
falls back. A root-only account change moves only the line binding, not
the card roster or epoch; the root receives its own exact runtime admission.
A child controller provides only its declared bind, mail,
cancellation and recovery services; an undeclared service grants none.

## 2. Tiers and workspaces

Spawn requires template, nonempty prompt, portable output schema and tier;
omissions are all diagnosed before execution. Clip tier to the template
ceiling rather than refuse; report the effective tier. `read_only` and
`execute` omit workspace writers in Direct and nested menus and fence hidden
invocations. Instructions follow the filtered catalog, which still passes the
exact provider's admission check. Plans keep their canonical mutating
capability, and read-only Code Mode markers and granted topology names
remain. A tier is not a sandbox: all three tiers allow processes with host
authority. A parent tier never limits child tier or adoption. A read-only
node with the adoption grant can land a child's candidate even though it
cannot patch the checkout with file tools.

Inherit (default) shares live cwd; fork mints a mutable worktree or, below
mutate, a detached snapshot. One sealed input requires a copy (section 4.1).
Share only file-disjoint writers or sequence them. Copy fences follow the
actual checkout, including inherited copies, regardless of tier.

Omitted runner uses the frozen card default then parent's runner; explicit
`local` means the parent's runner, even remotely. Other names resolve against
current pairing and readiness before reservation. Unknown/unpaired and
unreachable placements are distinct refusals. The description advertises
paired names, not paths, addresses or link state. Receipts and rows use saved
runner identity. Genesis freezes explicit root placement before publication;
reopen checks node services and installs its VCS port. Local has no persisted
runner id. Stamp, base and occupancy identify runner plus path. Inherit
cannot cross runners. A cross-runner copy carries live state as a Git bundle
(section 16) and refuses before reservation if the source is local, the
target port or copies root is missing, or a candidate input is named. Bind
and stages use the saved identity, not the original alias.

### 2.1 Bind

The child's account kind, model, effort, tier, composition and protocol come
from its own frozen card. An omitted effort uses the model default; no field
falls back to the parent's value, even for the same account and model. The
snapshot pins the exact provider tier id. Missing account/model refuses
before spending a node. Catalog and tier checks use the exact Ready route;
rebind revalidates. After checking the caller's menu and before admission,
read the current root line head and resolve the card kind under chapter 02
section 4.4.1. For the root kind use that head's own account; otherwise use
its choice, or the Ready bare default, then the sole Ready account. Failure
to read, fill or match kind refuses the spawn without using the caller's
account or unconditionally using the bare default. A failed fill names the
kind. Commit the exact resolved reference in the node and spawn receipt
before bind. Replay, reopen, mail, recovery and followup keep it, including
quota retries; a changed choice affects only new spawns.

Native enrollment selects a candidate presentation, not fresh authority.
There is no independent catalog probe before resolution. One authenticated
resolution affirms the exact model, mode and tier before create. If the mode
drifts, refuse with the model and both modes and ask the caller to choose
another model. Unlike a root model rebind, the child does not derive another
presentation from the authenticated row. Transient catalog lookup follows
chapter 01 section 6.2: one retry within the original startup budget, only if
the bounded delay, full lookup and startup reserve fit; release compatibility
and lifecycle locks and the Ready lease before waiting. Return the lookup
cause instead of sleeping past that budget. Reopen and recovery use the
ordinary operation budget with a startup reserve. They do not get a caller
startup deadline during recovery or retasking. Do not retry authentication,
policy, absent-model or invalid-evidence refusals. Keep safe causes and
physical attempt counts, not response prose. OAuth re-resolution follows
chapter 01 section 7.4 on the child's exact tuple between rounds: charge its
own turn, report the remedy on refusal before inference, and never fail over.
This check also applies when a Start, followup or mail wake occurs after the
admitted window, or the running attempt crosses that window.

Tree pause and rebind refusals stay typed across the host boundary. Keep
typed advice, exact account/credential-gate or source session identity and
any semantic remedy across startup, reopen, delivery, rollback and
recovery. Render operator guidance at the shell, not in model-facing results.
Code alone or message substrings are not a classifier. Deletion provenance
derives from the durable abandonment kind. Delegation widens no grant,
workspace, occupancy, approval, effect or credential authority.

For an eligible pinned OAuth account, refresh before checking Ready. A
readiness refusal spends no node, attempt or copy. Exact operation replay
returns its recorded receipt before current readiness; conflicts and prepared
operations cannot dispatch. After admission, a definite create refusal
(`spawn_refused`) unmints and settles the receipt. Store capacity is
definite; otherwise require an exact accepted-create miss on the same store
after return and neither held lease nor storage unavailability. Existing
sessions, lookup failure and uncertain creation or startup need recovery.

Creation, Start acknowledgement and live registration share one 120-second
startup deadline, starting before reservation. Reserve ten seconds of it for
startup after catalog resolution. The startup reservation fences sealing
during unresolved startup. Persist the reservation before create, locator
before Start, and acknowledged turn before registration. Deadline or
cancellation requests the independent owner to cancel and release; no abort,
replacement dispatch, rollback or partial seal. A late ack joins that
release. Publish the released locator before clearing the reservation; a
failed release stays fenced. Close and interrupt return after requesting
cancellation; bounded joiners and shutdown use section 16. A durably
registered turn can finish before its response, so never restore it over
completion.

A fresh accepted Start retains its exact-turn control/result observer even if
already terminal. A Duplicate rejoins only that exact live turn; otherwise
release and reconcile the recorded result rather than dispatch again. A
retired Duplicate corrective Start returns a typed reconciliation refusal.
Keep its prepared context and recovery-required status; the monitor cannot
overwrite it, and reopen settles from the feed. Only a definitely
storage-refused Start on a fresh genesis permits archive/delete, under an
atomic cleanup claim before the first release/archive/delete await.
Cancellation that wins first retains genesis for later explicit GC.

## 3. Grants: which tools a node sees

Compile grants, never show then deny. Root carries `may_spawn`; a child
carries it only with a nonempty menu and depth remaining. Spawn, wait,
interrupt and close require it and remaining depth; spawn also needs a menu.
List and send require it or peers; discard requires it. Submit is non-root
only. Adopt requires `may_adopt` (root or an eligible template). Recovery has
no model slot; see sections 4.5a and 14. The topology paragraph requires
compiled spawn, the assignment sentence compiled submit; Start states actual
tier and workspace.

Grok and OpenRouter (pi) replace the granted wait/interrupt slots with their
own await/stop names, claiming the process-only names exactly once (section
4.4). Leaves or nodes without that grant keep the pack's process-only
entries; Codex, Claude and JSONL keep the Plak names. A recorded incompatible
Grok or pi projection refuses reopen rather than silently changing names;
Grok Direct refuses such a projection at admission. Instructions, spawn,
adopt and submit remedies use the presented names.

Each child binds only its frozen optional tools, refusing unsupported routes.
A root created on the exact root template's account and model freezes the
selection, reachable tool/MCP tables and resolved MCP records; another tuple
freezes none. Omitted wildcard MCP tools at create leave a Settings notice.
Clear, fork, rebind and reopen retain that selection across tuple changes. A
route that cannot serve it refuses rebind before durable work, naming the
tool and fresh-session remedy. Live template edits affect new sessions only.

Exact reopen uses the runtime's frozen outer and nested presentations, not
current definitions or a parent's data. Fork keeps that presentation while
rereading instructions; compaction keeps it too. New children and explicit
Switch/rebind compile current definitions while inheriting applicable skills
and pending epoch. Executors are current, independently identity-checked
code; old schema inputs are not upgraded in place. Only a presentation with
`acknowledge_recovery` offers that remedy; otherwise suggest operator
recovery or explicit rebind without changing the held turn or operation
guards.

### 3.1 The spawn graph is the capability grant

The roster writer controls all directly or transitively reachable template
capabilities. There is no parent-subset check on optional tools. Validate
each tool reference at load (including MCP server/tool allowlists) and its
exact route at bind; the edit ceiling still uses clipping, not refusal.

## 4. The ten tools

The topology registry owns tool IDs, closed schemas, serial/nested admission
and effect classifications. List and await are read-only; other topology
effects mutate. Requests deny unknown fields separately from other schema
errors. Failures carry a code, bounded message and optional typed advice
(section 2.1). Replay matches tool name and full canonical request digest,
including refusals; a different request at the same call id needs recovery.

### 4.1 `spawn_agent`

Probe product capacity before bind, mint or tree writes (chapter 02 section
2.2 and section 10.1 below). Storage refusal spends no child or attempt, does
not stop existing work, and gives a path-free operator remedy, never advice
to delete files or retry. Only operator doctor output names the volume.
Enumerate only permitted templates. Unknown in the epoch and known but
off-menu are distinct refusals; neither invokes the binder. The schema must
be a portable object without references, combinators or open additional
properties. Bounds and exact request/receipt fields belong to the topology
registry. A description labels the attempt but does not bind it. The receipt
names the admitted attempt, effective tier, saved runner and workspace mode
(plus base for a copy); it is not a result.

Exactly one sealed input is allowed, and requires fork. Mint over its pinned
commit/snapshot rather than live state; spawn never merges. An attempt id
without a seal is `input_not_sealed`. A conflict input supplies the
marker-bearing files but pins the original target snapshot as the resolver's
base; seal records the source it resolves, and only that target may adopt it.

### 4.2 `list_agents`

Divergence counts exclude empty work and mint-time dirt: a fresh dirty-parent
fork is zero ahead and behind, a later live edit counts once, and committing
only the base tree adds nothing. Rows without a base have no divergence
counts. Git counts differing commits and at most one dirty increment after
comparing tracked/untracked nonsecret changes against HEAD and exact raw base
bytes; no filters, rename detection, object writes or optional locks. JJ
counts nonempty commits in its base ranges, excluding copied base content on
the parent side. Reads are bounded; observations cached for one probe never
survive a later render.

Candidate rows expose immutable commit and base plus kind, conflict/target
and resolution/acceptance lineage. Retained unadopted conflicts are separate
from the producing attempt's ordinary candidate. Presentation may truncate
whole conflict-path entries; durable records never do. List uses the paired
runner name if retained in configuration, else its saved id.

List does not acknowledge mail. Unread inbox previews and optional newest
read headers are bounded separately from full delivery; Result headers
include attempt, status and candidate. Result envelopes report exact output
byte size, excerpt truncation and how to retrieve full output; named waits
can reread it. Agent rows expose prompt size and description, not prompt
text, and preview large output. The spawner sees the attempt's durable
transient-resume count separately from submit nudges and the same parked
marker as await. Unchanged process-local waiting state requires no save or
waiter wake.

Compaction observations derive per attempt from retained workflow facts
(committed, failed, no eligible, and latest committed before/after measure).
A separate observation cursor neither spends turns nor doubles counts on
reopen. Unassignable facts are not attributed; incomplete coverage is marked.
No peak input or capacity derives from billed sums or invented measurements.

### 4.3 `send_agent_message`

Send bounded nonempty mail to a peer, never self. Default purpose is
coordinate; only reply requires a valid reply link and others refuse it. Only
the host authors Result. There is no delegate/replace-running-task purpose.
Priority defaults to urgent for a parent to its active running child and
deferred otherwise. Steer keeps the current turn token. Output schema,
refresh and recovery acknowledgement are followup-only (section 5.3). A
recovery acknowledgement is the current attempt, from its direct parent with
mail authority, not ordinary permission. Refresh is opt-out for eligible Git
live forks; explicit true on ineligible copies refuses (section 6.8).

A receipt identifies the mail and started, queued or steered disposition,
plus any bounded refresh, recovery warning or configuration notice. Reports
on refreshed/skipped/conflicted copies ride the child's Start and count
against queued bytes, not the sender body. Replay preserves the notices
without redoing the rebind or refresh. A successful new Start is distinct
from rejoining a live turn: if another command wins Start, deliver instead as
follow-up once live and record queued only on admission. A missing admission
is not success. Serialize competing mail Starts; a busy slot is not a child
fault. Section 9 governs interrupted-turn redelivery and the one send
deadline. Only the send that opened the attempt can withdraw it, under
section 14.3's guard; uncertainty retains it.

Bound unread records per recipient and queued bytes per tree. Prune old
acknowledged headers, keeping the current-attempt Result witness for each
eligible nonclosed child even when outside the read preview window. IDs
increase across pruning and numeric reconstruction; malformed saved IDs
refuse. Replay treats pruned mail as consumed. Pruning never republishes a
Result. Fit the escaped envelope without dropping it for output size alone;
full output remains on the attempt. See section 5.3 for followup refusals.

### 4.4 `wait_agent`

Placement-held descendants remain live. Runner loss itself neither settles a
wait nor interrupts or mails the subtree. Local deadlines and urgent mail
still apply; Stop cascades. Other runners continue under the shared account
budget. Drain/replacement during a placement wait retains the attempt without
child closure or mail; reopen applies section 14.1. Only an explicit Stop
takes the interrupted-turn path during a placement wait. A nonrunnable but
resident entry still retires normally.

Await is one capability for managed children, their mail and (where the
presentation supports names) the caller's own processes. Plak's wait names
only children, or implicitly all pending ones; check distinct bounded targets
and clamp positive timeouts. Process IDs issued by another session or
inherited only in history are not authority. A named own reaped process
reports already reported; a named terminal wakes even if terminal at entry.
Rows are service snapshots, including released (relinquishment, not exit or
signal authority); they consume no process notice. Unnamed process wakes
require a newly terminal, unconsumed transition of the caller's own job after
admission. Re-resolve the service on polls and subscribe before the read,
with a bounded safety tick; attachment cannot replay a consumed transition.
Plak's receipt has no named jobs.

Grok's `get_command_or_subagent_output` and pi's `wait` split positive
numeric/process IDs from child IDs. Process-only calls use chapter 01's pack
behavior with identical leaf bytes and no tree receipt. A mixed call checks
own process identity for the entire request and returns the topology
envelope, including read-only job snapshots (automatic process notices can
still report them). Zero means snapshot; omitted means snapshot for Grok and
ordinary bounded wait for pi. For pi's bare call, a finished unreported
process or no pending child selects the process-only path, with an empty
tasks list when no processes exist. Otherwise watch pending children and own
running jobs. A retained call-id receipt wins over current routing. Pi stop
and Grok kill dispatch process IDs to process stop and child IDs to the
current-attempt interrupt, never close (section 4.5).

Wake on settlement, watched question, reply or urgent mail. Deferred
finding/coordinate rides the next return; if it is all a bare wait has
pending, return it immediately as settled, not a mail wake. Sealing has not
settled; interrupt settles without result. Timeout is not cancellation. Steer
or Notice returns current rows without its text and saves no receipt alone;
process wins over Notice but not consumed mail or steer. Keep only host-side
bounded complete-id presentation subjects from the outcome, not the result
preview; an empty row set has no subject. Rows identify attempt, status,
sealed candidate if any, quota/reset only if known, failure, and usage only
when measured (not zero for a running row). Parked rows show own jobs and
live children (empty lists still denote park) or live network readiness,
absent during wake admission or ending. Interrupted rows show recorded cause
and held/pending/running loss continuation when applicable.

Bare wait delivers each new settlement once to this caller. Submitted,
Completed and Adopted of the same attempt share one delivery; other
transitions do not. Delivered children with any unread unclaimed mail remain
watched with no output reread. A bare wait refuses if it has no pending
children. To determine whether a child is pending, check for unread unclaimed
mail beyond the inbox preview limit. Named waits immediately reread an
all-delivered set, but a delivered row does not wake a mixed wait. Any API
acknowledging a matching Result marks delivery; that witness preserves
delivery and direct-slot release through reopen. Without it a process-local
delivered mark may be lost on reopen.

**Output budget.** The serialized budget is 256 KiB. Always return row
skeletons and process ids. Budget whole serialized items in target/arrival
order: new settled outputs, mail, named output rereads, then job tails. The
first item is whole even over budget; later outputs/tails may be skipped,
while plain mail stops at the first non-fitting envelope. Pair a Result
envelope with its output regardless of mail order; a Result represented by
its row renders only identity. Withheld output retains its delivery and
Result obligations; withheld mail stays unread. A withheld reread does not
undo delivery; name that id alone to retrieve it. Name the omitted categories
in the receipt only when nonempty. Nothing acknowledges mail that arrived
outside the returned batch. Even a subsequently clipped tool observation
commits its acknowledgements; retained read previews remain available.

An await that consumes mail or delivers a new settlement saves one receipt
under its call id, with exact output, prior mail snapshots and new delivery
marks before returning. These marks become final only when the caller's
branch proves commitment. All presentations use the same kind. Same-turn
replay reuses it; pure timeout, snapshot or other wake without consumption
does not save one. Use the terminal fact, not the failure kind, to tell
whether the exchange closed: completed, cancelled, driver-closed failures and
context-capacity stops all count as closed. Apply only the caller's feed:
- A committed `HistoryAppended` call id retires the receipt regardless of
  later compaction. A closed-exchange terminal retires remaining receipts
  for that turn (including nested waits and submit-harness rounds).
- A Code Mode cell's topology call is named by the cell's origin turn and
  its derived nested call id, which history never commits. Its receipt
  belongs to the turn active when the call arrives, the turn driving the
  cell. Once the cell stored the answer, its line reports the call on its
  next facts message, ahead of that message's records, and the report
  retires the receipt as a committed call id does. A report lost with the
  line's activation leaves the receipt to its terminal.
- An unclosed terminal, including abandonment, restores mail and forgets
  new delivery for remaining receipts. A recovery-required terminal leaves
  them for its closure. Operator invokes are not in canonical history and
  restore at the next terminal. Restore from saved snapshots even if
  ordinary read history was pruned; never remove other callers' receipts.
- A cell's wait still pending at its turn's terminal is retired, and the
  line answers the cell's call `wait_caller_settled`, so the cell does not
  wait on; the watched children's results reach the idle caller as mail.

The root actor applies its tree feed at exactly four points: model-round
committed prefix at ModelStarted, command acknowledgement's sequence,
prompt/wake admission to tail, and terminal or idle entry to tail (including
open, recovery, idle workflows and release). Bounded passes never extend to a
newer prefix or refold behind retention; defer that to a tail pass. A missing
round prefix skips with bounded debt (durable rounds require one). The child
applies its own live feed as records arrive. Idle observation and child
notification do not project the root; reclamation/retention can run on tree
changes and a periodic check without saving a no-op. Replaying after a lost
tree transaction applies the same prefix via the cursor. A prompt admits only
after the tail pass, so rolled-back mail can ride it.

A parked await watching a sender is the sole consumer. Delivery already
claimed is excluded. Send waits for consumption or departure, then rechecks;
cancellation/final timeout releases the claim under the same lock and wakes
the sender. Caller settlement abandons the wait, not watched work.
Cancellation before polling wins over ready mail; a synchronous completed
result stays acknowledged. If the caller's turn ends first, the wait refuses
with `wait_caller_settled` without changing the watched children. A cancelled
wait that has not returned mail acknowledges none of it. Other effects retain
their owners.

### 4.5 `interrupt_agent` and `close_agent`

Both accept an optional expected attempt id and refuse `attempt_mismatch`
when it is stale. The initial response acknowledges durable intent and
observes dispatch only if the exact owner actually received cancellation, not
merely if release was polled. Wait at most the cancel-settle bound for that
signal; expiry or dropped sender still acknowledges intent, never release. A
later retirement fault goes to recovery/notice regardless of response timing.
A join timeout does not settle the prepared operation or authorize a second
fault. The host acknowledges a close even when there is no live canceller.
Navigator close, interrupt and stop-all behave the same; completion and
receipt settle asynchronously and pending replay cannot redispatch. See
section 9 for attempt and descendant effects.

Close stops promoted jobs before sealing. Failed turns, including
recovery-required, stop their own promoted jobs with attempt-end attribution
unless committed same-key release leaves them to a successor. A cleanup
failure stays unresolved. Interrupt preserves promoted jobs and their
same-branch services; parked child jobs stay visible/count as live jobs. Grok
kill and pi stop on a child run interrupt under its receipt kind, with no
expected-attempt argument; ordinary grant/refusals still apply.

For a legacy runner job-read refusal recorded during child creation without a
bound child or turn, recovery and `close_agent` check the deterministic
accepted-create identity before settling it. Proven absence or an authenticated
never-started genesis allows a `spawn_refused` settlement without retrying
creation. Retirement of a retained genesis is durably fenced before
archive and delete; a retry finishes the same retirement before settling the
attempt. Missing or inconclusive evidence does not authorize retirement.
Cleanup waits for a child-minted copy's placement and never removes a
workspace the child only inherited.

### 4.5a The operator's retry of one child's recovery

Recovery has no model tool. JSONL `recover_agent` uses the operator port
regardless of caller, for an exact non-root child of a live, interrupted or
terminal-cleanup tree. An optional stale attempt refuses; an ineligible
settled node reports current state without a receipt or another recovery. If
session settlement leaves interrupted VCS work, report the blocker; close
after inspection. The confirmed Agents action also fences tree, revision,
child and attempt, allows failed-idle or recovery-required, and is not root
Recover. It runs tracked by the hub without holding the tree mutex during
lease wait; shutdown joins then aborts within its shutdown bound before
release.

Only the explicit retry port waits for a lapsed lease: poll within 35 seconds
and release the child between tries. A live owner/startup/release is not
waited on; a late release clears its slot and schedules recovery on return,
not on the joiner's deadline. Pre-settlement refusal never faults or settles
the attempt, although reopen can advance the locator. Distinguish lease held,
live owner, unavailable storage/session, missing executor-owned evidence and
ambiguous VCS. Local finalization debt alone is not missing evidence. Report post-settlement VCS/publication failure separately.
Section 14.2 owns exact recovery and its terminal outcomes.

Only executor-evidence refusal and incompatible-build session reconstruction
are terminal refusals. Keep a content-free reconstruction category, not
executor text. Remember the refusal for the current attempt in process.
Automatic retry stops, list names close and the reason, and close marks the
attempt failed with that code and releases its slot. Restart re-observes it.

### 4.6 `submit_result`

Only a child with its current token can submit bounded schema-valid output.
The host reports root and stale-token refusals separately. Identical bytes on
that token replay; different bytes conflict. Refuse while own jobs or child
attempts run, naming ids and only remedies the caller can invoke; idle JSONL
uses the same JobHost. A leaf does not receive remedies for topology tools
that it cannot call. The receipt identifies the attempt, not a candidate
before seal. The operation stores token, output digest and size, not a
duplicate output. See section 5.2 for settlement.

### 4.7 `adopt_candidate`

See section 7 for authority, conflicts, evidence and revert. Marker
acceptance is explicitly opt-in even at the root. Running jobs do not prevent
landing; a stored warning identifies processes still using the target. Return
exact before/after identity and total change count; Git's bounded path
display keeps rename pairs and is lossy only in presentation, not path bytes.
JJ omits the optional changed-path list.

### 4.8 `discard_workspace`

Explicit discard relinquishes the named copy and its exact unadopted
candidates, which are fenced before removal and never adoptable afterward.
Refuse live/unresolved occupants or a dependent live copy base. Save
`discarding` and prepared operation before removing; only acknowledged
removal publishes `discarded` and a successful receipt. Failure retains
reservation, files and pins for recovery; pending replay cannot remove again.
Reopen faults nonclosed occupants, not the owner of the removed copy.
Unresolved session/seal work is not discardable.

After close, seal or adopt, prune a copy only when all occupants are closed
and settled and no unadopted candidate protects it. Open finished copies
remain for followup. Pruning waits until actual turn ownership and every turn
waiter have ended, even after a terminal clears the active-turn view. A
failed-turn rescue snapshot therefore retains its copy until it finishes.
Drop the copy base, not independent retained candidate pins. Failed automatic
prune restores prior status and faults the root, not closed nodes; retry on
reopen. An old discarding row whose occupants closed can be retried once per
process. Already absent Git directory and registration count as removed;
remove only the owned branch.

### 4.9 Error codes

`TopologyErrorCode` owns the closed wire vocabulary. Unknown or obsolete
spellings do not deserialize.

## 5. Attempts

The attempt owns submission, turn/token, failure, block reason, usage and
candidate, not the reusable node. Output is derived from its submitted
intent. Running/submitted are nonterminal attempts. Completed and failed
nodes are idle; closed and unresolved recovery-required nodes cannot run
normally. Finished-node accounting also includes those last two; an await
also settles on interrupted, never sealing. A failure specifically recorded
as abandoned turn refunds the attempt budget, not a generic failure.

### 5.1 `request_key` and spawn identity

A keyed spawn deduplicates independent calls using immutable admitted caller,
template, description, prompt, schema digest and input identities. Explicit
runner is part of the keyed brief when supplied; tier is not. Exact repeat
returns the original receipt regardless of current node, head or input
retention; changed brief or another caller conflicts without revealing its
child. A missing identity needs recovery, not reconstruction. The call-id
request digest separately deduplicates retries of one call. Retasked attempts
retain their predecessor. Store admission is in section 14.

### 5.2 `submit_result` and `completed_without_submission`

A live placement hold keeps exact driver, turn, attempt and token, spends no
turn and admits no correction. Same-runner reconciliation preserves the
binding and current release lease. Held wakes stay unread and unclaimed,
except mail committed to the held turn. Check the child's placement before
reservation and binding; a prebind closure withdraws the unadmitted wake, and
availability uses a fresh command id for the batch. An outage supplies
neither a timer nor consent. Corrective Starts wait outside tree/live locks,
and Stop wins before admission. Section 14.1 governs loss of the owner, not
the link.

Only a schema-valid `submit_result` supplies output, never last assistant
text. Persist anchored submission idempotently; deleting its view and
refolding recovers the same bytes. Submission alone seals or pushes nothing.
Attempt end closes descendants without mail and stops jobs before seal; an
interrupt preserves the attempt, its children and its promoted jobs.
Unresolved recovery does not itself end the attempt (see section 4.5 for
failed-turn cleanup).

On unsubmitted turn completion with live or newly arrived work, park. Live
work means own promoted jobs or children still owing reports, including
sealing, not interrupted or recovery-required. Release the bound turn and
settle await receipts but keep the session attached and the attempt/token
running without a nudge. Already-admitted queued follow-up binds instead,
even past the ceiling; its unsubmitted end blocks. A delivery racing the
terminal remains unread for a wake, unless the attempt submitted or is
ending, which refuses the send and settles it read. Wait for any in-flight
delivery before wake; busy startup/retirement alone does not mean terminal.
Interrupt racing the park decision wins; cells are cleaned up, never wake
sources.

The shared coalescer uses the role's triggers and guards: fixed one-second
child coalescing after arrival (with a separate safety tick), two-second
quiet window reset on changed root arrivals (section 8). A child wakes on own
job terminal, mail of either priority, or loss of last live work without a
report. Previously carried pending work is not a fresh trigger. A HostWake is
one new turn on the same attempt/token, spending a turn, with no park timer.
The ceiling blocks unsubmitted attempts instead of parking or correcting.
Cancel before admission leaves batch unread; after it cancel the exact turn.
Definite rejection releases the batch; a failed wake ends the attempt,
refuses waiting mail and records its ids. A possibly admitted wake whose
batch cannot settle is cancelled and held for feed recovery. Park itself
never settles the parent's wait.

With neither work nor submission, try at most one reminder and one force
Start, with durable per-attempt round identity, unchanged token and within
turn budget. Force is a prompt instruction, not request-level required tool
choice. A failed Start needs recovery, not a missed submission. A submitted
attempt gets no correction. Exhausting the harness ends
`completed_without_submission` and still seals a copy.

### 5.3 `purpose=followup`

Only the direct parent with grant can open a fresh attempt on an idle
completed, failed or interrupted node, with a new token and optional schema.
An interrupted predecessor becomes cancelled without result; prior output,
usage and candidates remain. Reuse the copy without adopting; a failed
partial candidate remains separately adoptable. Refresh eligible forks before
opening (section 6.8).

For a recovery-held child require exact current attempt acknowledgement and
first perform section 14.2 recovery without lease wait. Consent names
workspace uncertainty and authorizes no replay. Revalidate ownership,
workspace, schema and budgets before new admission. A held owner-loss or
handoff attempt may be superseded only without owner, owed recovery or
pending continuation; its old turn is never a resume Start. A spent ceiling
is not renewed except by a freshly admitted attempt. Recovery may commit
despite later refusal; preserve that fact and warning. Plain followup/steer
refusal gives the supported acknowledgement remedy (section 3). Exact replay
reuses the receipt and warning; a new stale acknowledgement refuses.

Distinguish active turn/seal/adopt, closed/no created session, unresolved
recovery, missing copy and changed binding. A followup admission refusal
never opens an attempt or changes the prior attempt's result. A changed
account, model, template or credential authority refuses with the cause and
new-spawn remedy, not location change alone for native OAuth. Keep the frozen
account reference. Only when account, model and adapter profile still match
may an explicit followup recompile changed provider configuration or
presentation at a quiescent checkpoint (chapter 01 section 5.7). Refusal of
that transition is also `followup_binding_changed`. Run caller,
grant, mailbox and capacity checks first; do not move jobs or fail over.
Commit locator/head and create lineage in the successful send, or
independently advance the locator if the rebind committed but send refused. A
crash after rebind commits but before the tree save leaves the child listable
and deletable, not recovery-required. The next followup converges to the
published head without another rebind. It does not dispatch beyond the
followup turn. Definite unadmitted storage refusal rolls back the opening,
not the session/history. Uncertain startup retains it.

Children use ordinary compaction at turn admission (chapter 01 section 10.3),
without a host idle fence. Terminal context limit is `context_exhausted`
regardless of ladder status; terminal content policy is `refused`, preserving
the provider reason. Neither authorizes automatic retry or rebind; advise
fresh child with handoff, not followup into the same conversation. For
context exhaustion and ordinary failed turns, show the partial candidate and
handoff recipe only after actual seal.

After stopping jobs, a failed turn with an active fork takes an exact
create-only rescue snapshot, without advancing branch, HEAD, index or files
or bypassing secret exclusion. Report the commit/ref or snapshot failure
alongside the original failure. Rescue refs are inspection evidence, not
candidate or session settlement authority. The failure path never snapshots
an inherited checkout. It does not create an adoptable candidate or clear
unresolved session evidence. Section 6.7 owns rescue-pin collection.

### 5.4 Followup after adoption

An adopted copy reactivates for the new attempt; only an active copy can
seal. Adoption advances a matching base to the accepted candidate's snapshot,
not when a later catch-up already moved it. Subsequent seals therefore
capture the new delta rather than reapplying the old one.

## 6. Sealing and candidates

A candidate pins the exact content and base of a minted copy; inherited
checkouts do not seal. Mint and seal use the same snapshot identity. Dispatch
existing copy operations by its artifact layout, not the launch checkout's
current backend; use the exact minted layout, not arbitrary nested paths. A
Git copy stays Git after colocation; a Git candidate cannot land into a
target now detected as JJ.

### 6.1 git

Snapshot the whole working tree using a private temporary index seeded from
the checkout's resolved index, not the launch index. Exclude protected paths
under the shared filename policy: unstage protected changed paths without
pinning their changed bytes. The example environment file remains eligible.
The staged-path scan preserves literal path bytes, including on an unborn
branch. The tree is the content identity; a deterministic wrapper commit
includes parent when present and does not alter HEAD, real index or files.
Git has no change id.

Mint over exact input or the parent's live snapshot, not launch HEAD. A
mutable copy owns its branch; a snapshot is detached. Only reclaim an orphan
destination with no recorded mint for the same tree-scoped identity; a stale
branch can be reset only if not checked out elsewhere. Workspaces and shims
are excluded from repository discovery as working changes. Publish the base
pin before installing the fence, clearing an owned orphan's stale pin first.

Seal pins candidate and base atomically without advancing the child HEAD.
Short ids resolve only in their tree namespace. Copy/branch and ref prefixes
have immutable full-digest ownership witnesses under one repository lock; a
collision refuses without disturbing either tree. Publish the full ref
namespace witness before the shorter copy claim, and remove both only when
owned branches and refs are gone, under that lock. The durable full-namespace
witness outlives deletion of the shorter claim, so an interrupted reservation
or cleanup remains discoverable. Deleting a workspace releases its base, not
retained candidate and adoption pins; an adopted candidate can still be a
spawn input after removal. Explicit discard relinquishes unadopted pins.
Cleanup keeps durable ownership until all required unpins succeed.

Publish exact before/after adoption snapshots together; the after wrapper has
the target snapshot parent, never a second racing snapshot or a target-branch
commit. Advance a still-matching producer base/pin in the same operation. JJ
publishes these pin families in its Git backend too. On reopen, interrupted
adopting rows queue base-pin reconciliation before hub publication/fence
construction or adoption retry. Skip no-base, unknown producer or proven
absent copies, not an unavailable probe. Acknowledge the reopened generation
before changing refs. Failure holds only affected retries until reopen.
Reconcile from the committed base, not by guessing whether target files
landed; do not replay landing. Publication failure after applying files
requires inspection. An empty landing's failed publication is unavailable
unless retrying an unsettled adoption; all failed retries of an unsettled
adoption retain its hold and provenance, including conflict or changed
target. Inspect and close, not blind replay.

Follow [Git isolation](04-security-and-boundaries.md#26-plakds-own-git-steps)
for supported Git, attribute/filter refusal and neutral subprocess
environment. Product Git runs without prompts, hooks, helpers, fsmonitor or
external diff. It uses private scratch and kills the process group at the
deadline. Read-only queries do not take optional locks. Refuse unsafe
filters, not the standard non-filter attributes or explicit filter unsets.

### 6.2 JJ

JJ wins over colocated Git. Every JJ operation runs bounded `jj` CLI steps
on a Git-backed repository, under the same subprocess bounds as Git, with
provenance refs written through Git into its store. A step loads no user or
repository configuration, so no alias redirects a revset or template; it
names commits only by validated exact commit or change ids and paths only by
quoted root-file patterns. A missing CLI refuses JJ operations, not Git ones.

Snapshots record actual files under JJ's working-copy lock; a colocated
checkout imports external Git HEAD as JJ does. Plak's own steps in one
physical repository, including aliases, hold one exclusive lock; external JJ
joins through JJ's operation log. A stale working copy refuses before
checkout and retains dirty files; Plak never updates a stale copy. A step
whose outcome is unknown, such as one killed at its deadline, requires
recovery.

Keep immutable commit and exact ordered merged-tree content identity,
including conflict terms; change id is lineage/presentation only. Git-backend
pins do not follow rewrites. Omit machinery and protected new paths; refuse
already tracked protected content before storing bytes.

Mint a new empty working-copy commit over immutable base F. Without input, F
has the parent's live tree and parent IDs, a sibling not descendant; with
input, F is that exact candidate. Create F with the new workspace and pin F. Dirty-parent mint is zero ahead/behind (section 4.2). Ordinary
parent edits/commits do not move the copy; rewritten ancestors can stale it.
An incomplete mint keeps its directory and reports recovery. Refuse a
standalone repository in place of a minted JJ workspace.

Forget registration before deleting its directory, then release the base pin.
Forget failure retains the directory. Abandon a synthetic base only when no
visible descendant needs it, never an input candidate. Replace a stale reused
base pin atomically. Remove and unpin require actual typed acknowledgement,
not scheduling.

Dirty/divergence probes never snapshot, initialize state or write index data.
Verify checkout and immutable trees; compare bytes when metadata is
ambiguous. Cache a verified stamp only outside timestamp ambiguity; skewed
remote filesystem clocks are unsupported. Dirty compares parent; divergence
compares exact base. Unexplained files, stale/sparse/conflicted state or
unproved parent merge never count as clean. JJ copies do not support
reclamation.

### 6.3 When a seal runs

Reserve mint under lock, perform VCS unlocked, then commit or abort; a mint
reservation is not a visible admitted node. Seal similarly reserves under
lock, dispatches unlocked then publishes the result. Seal the minted copy
when its attempt ends, not at submission. This includes the final turn
ending, close of a running child, quota block, refusal and fail-closed
session materialization; partial work does not require a submission. A
pending transient continuation or a bare interrupt does not seal. Close seals
only after the turn unbinds; a cancelling waiter seals only if already
closed. The terminal seal replaces any earlier seal of that attempt.

Unavailable placement defers an owed, not-yet-dispatched seal including
unpaid recovery and failed turns. Keep its exact reservation and sealing
state, no candidate/mail, no wait under shared lock. Availability drains
after admission/owner checks; a dispatched or ambiguous stage is never
restarted by readiness. Tree/VCS effects fail fast, unlike model holds.

### 6.4 Divergence

Compare whole trees to the immutable mint/adoption base, including committed
work; commit/change-id churn is not divergence. An equal tree unpins the
candidate before reporting none. An unpin failure is not an empty seal. An
empty candidate means the copy's content matches the base.

### 6.5 A failed seal is a fault

Seal failure leaves recovery required with the cause, never a result claiming
equal content. Reopen does not retry ambiguous in-flight seals (section
14.1). Preserve any unresolved session failure kind and seal once after
session settlement; another failure records `seal_failed`. An isolated failed
seal or interrupted seal is not settled by recovery retry: distinguish VCS
unavailability from ambiguous effect, inspect the copy, then close.

### 6.6 Dormant checkout reclamation

Current epoch age and soft disk budget select dormant forks, oldest idle
first for pressure. Never remove active, inherited, live-shared, unresolved
or unprovably covered copies. Delivery is not proof that owner/waiter/seal
has ended. No-follow probes and effects run unlocked. Publish intent, stop
occupant jobs, seal and acknowledge exact coverage and candidate, then
recheck coverage immediately before removal. Retain pins. Unknown ignored,
secret or independently staged versions retain the copy; the local cache and
exact managed fences are disposable. JJ lacks coverage.

A refusal backs off per workspace. External generation change, followup,
explicit discard or terminal remove/restore resets it, not an intermediate
seal or its own bump. Cache size during backoff unless generation, path or
trim outcome changes; bounded diagnostics classify attempts and changed VCS
details. Disk pressure does not skip backoff.

Under acknowledged intent and stopped jobs, only over-budget pressure plus a
typed static pre-seal coverage refusal permits trimming root `target/`. Never
trim after a post-seal change or uncertain operation. Prove a real ignored,
untracked directory with no unignored or secret leaves. Nested
repos/worktrees, case aliases, links, tracked or uncertain data and JJ are
retained. Trim is idempotent and preserves content/pins. No shared build
cache is configured by default.

Reopen resumes owned reclaim seal/remove/restore stages, not explicit
discard. Only a positive absent probe permits absent-removal success;
unavailable inspection neither removes nor remints. Followup revalidates,
restores exact sealed content at the same path and logical base without a
mint hook, then rechecks capacity. Reserve restored copies through attempt
advance, including failed admission/crash. Reuse partial material only on
exact coverage proof. Reclaimed Git candidates remain adoptable and spawnable
through the launch repository.

### 6.7 Conversation retention

`runtime_store.retire_finished_children` enables new retirement intents;
existing intents remain obligations after restart or disabling. Age starts at
attempt end, not delivery or read; the nonzero home age override applies at
startup to all trees. Current epoch count acts independently, oldest first.
Close requests immediate retirement under the same proof. Collect leaves
first. Live, undelivered, waited-on, unresolved, unsealed or unfacted-command
occupants are not eligible. Require terminal mail disposition or a result
witness no longer subject to return/rollback; absence proves nothing.

With `runtime_store.retire_requires_archive_receipt`, require local immutable
archive evidence for exact tree/child, attempt, head and approved pre-archive
revision. The operator-side shipper verifies durable remote archive; host
does not contact it and read-only trace does not check or set receipts.
Missing, stale, invalid or unreadable evidence defers with bounded backoff.
Explicit session deletion lies outside this guard. Recheck at intent and
dispatch, including archive/delete recovery against the pre-archive revision.
Guarded intents remain guarded after config change; outstanding unguarded
intents with a live runtime defer if receipts become required. Inventory
first; report blocked children and remedies with rate-limited diagnostics.

A result carrier may still return mail even if its recipient looks idle.
Require non-withheld closing evidence at the durable cursor. For a historical
accepted carrier without a witness, prove acceptance no later than cursor and
an authenticated quiescent current head published there; the complete suffix
cannot include that head publication. An identified turn may instead prove
exact acceptance and non-withheld, non-recovery terminal at or before cursor,
even during a later turn. Bound the scan and defer incomplete proofs.
Republish the witness under custody after rechecking command, binding and
cursor; a refused save does not invalidate already certified children.

After exact locator and runtime retirement proof, bounded custody-fenced
preparation excludes owners, holds, work and recovery debt. It closes
followup and keeps child/parent/attempt/mail ids, status, digest, exact
available result and short label, not prompts, transcripts or captures. A
guarded summary records receipt and archive digest. A preview does not
authorize losing full result. Only the facade may archive the exact released
head/revision and delete the next archived revision; it rechecks lease,
quiescence, process evidence and dependents. Refused archive keeps intent;
exact tombstone settles without rearchive. Delete runtime before collecting
attempts, child receipts, commands and read mail. GC preserves other
sessions' reachability. Allocation watermark prevents id reuse and no attempt
is refunded; retained caller receipts still replay.

Summaries are presentation-only closed rows, not carried by fork or export;
exact reopen recognizes runtime absence. Bound summaries by evicting oldest
completed, never pending. Report refusal class without content, as
housekeeping rather than projection debt. With all writers stopped, operator
may abort only before archive/tombstone, restoring prior status and exempting
that attempt, not later attempts. Closed stays closed.

Never expire unadopted nonsuperseded nonempty work. Keep candidate, minimal
closed producer and required ancestors even after conversation retirement. It
stays listable, adoptable and spawnable, but accepts no followup. Unknown
ignored or secret files, or uncertain checkout contents, prevent sealing,
reclamation and retirement regardless of either bound. Bounds are soft when
safe collection is unavailable or protected work remains. Collect spent/empty
candidates by transferring exact ids to durable unpin intent in the same
save; drop all candidate/base and before/after refs unlocked and acknowledge
only success. Reopen retries idempotently. Rescue ownership is prepared
before snapshot, names exact pins and transfers to that same cleanup on
conversation collection. Even a refused snapshot can owe empty cleanup.
Maintenance and tree deletion inventory owned rescue and pending refs,
including after rows disappear.

### 6.8 Live-fork catch-up

Only an idle Git live-state fork can refresh before followup. Rehydrate
first. Require no jobs, attached owned branch, no unmerged or independent
staged content. Snapshot, inherit and candidate-minted copies never refresh
and explicit true refuses; JJ reports skipped. Default catches up, false opts
out. Preparation errors skip with a bounded reason.

Merge whole parent P and child C over logical base B, not HEAD; no parent
tree change means no refresh. Conflict leaves exact old files, branch, index
and base, giving paths to parent and child. Clean prep writes a deterministic
checkpoint Mc with P's tree and parents old HEAD and P. Reserve mailbox
capacity including the bounded Start line. Publish a plan binding request
digest, snapshots, result, branch and old/new heads before copy writes. Apply
an atomic worktree-only patch, CAS branch, reset only index to Mc, CAS base
pin to P; then advance row/generation and admit. Child deltas stay
uncommitted. Pending ownership blocks other followup, adopt, discard,
reclamation and retirement.

Check branch, original or new head, exact original or merged content, and
old/new pin before write; new head requires merged content. An untouched plan
can be abandoned, holding old base. Reopen or next followup reconciles an
unowned plan: original head and original bytes abandon, original head and
merged bytes finish branch/index/pin, new head and merged bytes finish
index/pin. Equal original and merged content permits completion. Divergent
post-write state keeps intent and copy until operator restores an exact known
state. Recover prior idle status only when no VCS fault remains; do not
change prior result. Interrupted pre-plan prep skips; a completed report
remains keyed to its send even after another plan supersedes it. Replay never
reapplies the refresh or adds its Start line twice.

## 7. Adoption

Adoption is acceptance, not a separate vote. Merge the sealed delta into the
caller's own checkout against its current snapshot and candidate's recorded
base. Never checkout or modify the child's files; on Git apply ordinary
worktree changes with new files untracked and no commits to the target
branch.

The root checkout never receives a Plak-authored commit.

The root commits, pushes or opens a pull request only on user instruction
using ordinary VCS tools; the host has no commit or pull-request tool. Use a
fenced reservation and unlocked landing, then publish the outcome. Ambiguous
adoption opens under recovery hold, not retry. Keep adopter, evidence, and
exact before/after provenance after copy removal until candidate collection;
no merged-at commit on refusal. `list_agents` and `plakd session show` expose
the adopted merged-at commit and its before identity. A process warning is
part of the stored receipt.

On either backend, pin a conflict over the original target tree. Reserve
its ordinal and ownership before unlocked publication. The refusal
names the new candidate and both remedies: spawn a fork resolver with it as
input, or adopt it with `accept_conflicts`. Record source, target, paths and
producer lineage; a second conflict while accepting a resolution does not
mint another conflict. Landing a marker candidate requires explicit
acceptance; check a resolver's recorded paths for remaining opening/closing
markers (even on a spent resolver). Remaining markers refuse
`merge_conflict` and name those paths unless explicitly accepted.
Merge resolution against the original target, preserving later edits.

Pinning a conflict leaves the source directly adoptable until an acceptance
succeeds. Acceptance marks source and conflict aliases adopted via the
accepted resolution. Advance the matching source base to original work, never
the marker snapshot; advance the resolver's own matching base to its work.
Hold both copies during landing. Any acceptance supersedes alternative
conflicts/resolvers, including late seals; refuse resolving or landing them
again and name the accepting id. Superseded is not adopted. Keep source
acceptance and conflict records while an input copy still needs them;
maintenance conservatively protects until removed/discarded, with no
live-copy protection in a deleted tree. Spent records otherwise unpin
normally. Seal from immutable resolver workspace lineage, not live candidate
lookups; inconsistent lineage refuses. Once resolver base advances past its
conflict base, seal ordinary deltas even after reclamation or source
collection. A nonresolver remains ordinary even if its input was collected.

### 7.1 Base identity and expectations

A snapshot token is commit plus content. An expected target may match either
or both; mismatch against the fresh snapshot reports its current identity
with nothing applied.

### 7.2 The git recipe

A target snapshot failure is `mint_unavailable`. After the snapshot and
target check, merge the immutable snapshots over the exact recorded base. Use
a private, binary-safe atomic patch, no textconv or external diff; publish
exact before/after wrappers even for zero changed files. Only Git's
merge-conflict exit status reports `merge_conflict`; other failed merge exits
are `mint_unavailable`. Report exact deduplicated path/kind evidence,
including binary precedence, with whole-entry bounded display; preserve raw
path whitespace. Only an apply refusal indicating context, index or
existing-file mismatch yields `target_changed`; permission, format and
repository errors remain typed VCS failures. A second snapshot cannot
establish that the target moved.

Only textual contents/add-add conflicts pin a separate conflict candidate,
leaving files/index/HEAD untouched. Mixed or nontextual conflict is only a
refusal.

### 7.3 The JJ recipe

Merge exact immutable base, candidate and current target trees with JJ
itself: rebase a scratch commit carrying the candidate tree over the base
onto the snapshotted target working-copy commit. Do not rebase/squash child
history or include post-seal edits. Check expected identity against the
target snapshot. A new conflict leaves the target's files and working-copy
commit unchanged and reports contents paths. A wholly textual conflict pins
its JJ conflicted tree over a frozen copy of the exact target tree; both stay
hidden and readable through their pins. A resolver does not descend from the
target's working-copy commit, even when the target is clean. Resolver
checkout materializes its markers; a resolver must remove both JJ conflicts
and remaining markers on the recorded paths, unless explicitly accepted.
Explicit acceptance of a pinned conflict preserves it as a JJ conflict; it
does not accept new conflicts with later target edits. Refuse a landing that
would overwrite an untracked target entry. Squash a clean result into only
the target's working-copy commit, which JJ checks out. Child files and trees
are preserved. Count exact changed paths. Abandon scratch commits afterwards.
Uncertain squash or provenance publication needs recovery, not global
rollback. A started step finishes or reaches its deadline even if the caller
stops waiting.

### 7.4 Authority and refusals

The root or a node with `may_adopt` can land only sealed candidates from its
subtree, not its own work. Refuse wrong resolution target, spent/discarded
resolution or already accepted work. Refuse JJ landing into a copy on
which an unfinished copy depends; Git does not rewrite that descendant.
Refuse an input delta not already covered by this target, including a base
accepted elsewhere without an adopted carrier. Read saved mint input
identity, independent of live ancestry and later base changes. Own acceptance
or inherit acceptance in the same checkout covers it. Otherwise follow
transitive carriers proven by ordered seal/adopt facts, including later seals
from input copy or adopter; not wall time or repository guesses. Name the
missing input/adopter; when an inherit adopter is in another checkout, ask it
to land there, not seal. A relinquished input or same workspace is not a
blocker; clean removal does not relinquish one.

### 7.5 Review evidence

Review evidence is opt-in. If required, accept only an attempt in the
caller's subtree whose output contains this candidate id. Persist supplied
evidence on the candidate whether validation was required or not.

### 7.6 Reverting an adoption

Only the original adopter may reverse one adoption delta, with the exact retained
matching before/after pins and no later-sealed still-adopted work in
participating copies (reverse that first). Revert and marker acceptance are
exclusive. Merge before into current against
adopted-after, preserving unrelated edits. Conflict changes nothing and
creates no conflict candidate. Apply through the same Git worktree patch or
JJ squash as adoption, without overwriting original
pins. JJ restores the exact prior tree, including JJ conflicts, when no
later edits intervene. It does not rewind the operation log or repository view.
JJ refuses to reverse a JJ conflict if later edits changed that
conflict on a path the reversal would touch. Hold all copies; interruption
needs inspection, not auto-retry.

Clear acceptance of the accepting candidate and adopted aliases and stamp
resulting target/adopter. Restore copy bases/pins only if still at their
accepted commit. Other alternatives stay superseded and name the reverted
acceptance; a second revert refuses with its snapshot, not a second patch. A
later acceptance clears reversal stamps. Re-adopt retained pins even after
Git reclamation; a resolver whose source was collected does not recreate it.
Report reversal as tree information keyed to that operation, not another
adoption milestone.

## 8. Wait and pushed completion

Push at most one host-authored Result per terminal attempt, after seal for
copies and after turn end for inherit. An interrupt or close sends no result.
Include attempt/status, sealed candidate and bounded first-line excerpt, not
full output. Capacity overflow drops the push and faults the child by
attempt; wait still has its result (section 4.4).

Interactive idle roots with auto-continue wake only on new process notices or
unread Result/Question, after the quiet coalescing window. A user prompt
always wins; busy root, delivery/admission, recovery, closing or paused
restored work prevents waking. Empty stale pause is not restored work. Other
mail rides next admission. Process-only wake works without a tree; command
identity includes all triggering process IDs, not notice text. Use a
host-authored Instruction to continue, not a user transcript row; a
content-free system note identifies triggers. Driver inserts/consumes notices
at admission. JSONL stays explicit-prompt; run-until-idle does not depend on
interactive auto-continue. Waking roots and parked children may end turns
with live descendants. JSONL roots and interactive roots with auto-continue
disabled must use `wait_agent` to learn results before ending their turn.
Round capacity resets on a new turn only; no wake merely because the prior
turn exhausted rounds.

Interrupt/cancel or typed root quota exhaustion suppresses wakes until new
user prompt, not quota reset. Quota suppression persists from terminal facts
and keeps mail unread. The host neither limits consecutive wakes nor saves
their count. Each wake requires new external work. Placement gates preflight
compaction and reservation; unready defers without consuming, suppressing or
producing paid triage. Run-until-idle waits with its prior result intact.
Other roles/readiness are in sections 5.2 and 14.1.

Budget the full command and notice segment. A wake may use the ordinary
scheduled compaction trigger only when every root submission has a feed fact.
Do not repeat paid compaction for the same wake. A failed/interrupted
preflight retains mail and pauses until prompt; persist classified notice and
suppression or retain it in memory if save refused. Busy/unavailable context
or feed reads, and external writer busy on delivery submission, retry without
consuming, pausing or writing delivery. Retry after 1, 2, 4, 8 and 16
seconds. The sixth consecutive refusal writes one warning naming the failure
class; then retry every minute until the store answers. Log every wake
refusal at WARN under `plak.wake` with its typed store refusal class, such
as `busy` or `unavailable`, or `refused` for a permanent refusal. Never log
session content. Each wake retry prepares at most one delivery. In-process
rivals wait on the shared writer (section 14). Integrity, ownership and
compatibility refusals pause. Non-live trees do not reload on idle ticks.

Root and child use one hosted command ledger. Before dispatch, commit exact
command identity, bytes and selected mail. Root batch and product submission
commit together under custody; child intent has no product queue item. A
profile Switch on an existing tree commits its workflow and frozen pending
epoch together before runtime publication. Root send-now keeps the
exact target turn and kind. A rebuilt admission must match the joined pending
submission field for field; mismatch is an integrity refusal, not a new
write. Consumed or definite nonadmitted refusal retires the intent, while
uncertainty retains it. Preserve typed refusals. Standalone tree publications
may park until written or interrupted; compound root capacity refusal rolls
back both records and pauses the queue with input/mail intact, not host exit
or automatic retry. Cancel unprepared automatic continuations with notice and
no submission. Run-until-idle installs the candidate wake queue item only
after prepare succeeds; storage pause ends its wait without an undurable
item.

Select unread mail in arrival order under prompt budget; an unresolved batch
blocks a competing one of that attempt. Escape contents and use host-owned
attributes; introduce nonempty appended batches as untrusted data, not
instructions. Presentation splits user text and tree rows without changing
canonical bytes. A root prompt that fits only without mail, or is known
oversized, carries none; an oversized wake pauses. Exact retries keep
bytes/batch. Feed acceptance acknowledges, rejection releases, missing fact
stays unresolved except positive retention proof (section 14.1). A
withheld-before-dispatch terminal returns its batch and just its own delivery
marks to unread once. The projector applies the terminal and records the
`returned_admission` receipt keyed by command id in the same tree
transaction. The next accepted admission retires older return receipts. At
most one return receipt remains in the operation ledger.
Context-window wake terminals pause until next user prompt (including
run-until-idle followed by interactive open); never restore the wake to the
composer or duplicate the pause line. Unrecorded queue-capacity refusal
releases its batch and submission; uncertain refusal keeps both. Unfacted
user input can resubmit exactly on reopen; unfacted ordinary wake withdraws
unread.

Nested Starts save augmented prompt and mail ids before dispatch. Corrective
Start binds its previous turn and round, and advances that round only by fact
even with no mail. Mail Start names its triggering envelope and other
unclaimed unread mail; result context is separately framed. Parked-child wake
uses a stable attempt/generation/turn identity and Instruction on its live
session; insert own process notices and unclaimed mail, parent's as
assignment mail and others as escaped, untrusted blocks. Mail to a park never
claims live delivery or Start; it stays unread with queued/urgent-steered
receipt. Only feed acceptance consumes the batch. Bound command intents and
refuse at capacity, never evict unresolved work.

## 9. Interrupt, close, and resume

Joined cancellation is recognized as either a cancelled terminal or cancelled
error. A root interrupt cascades to running/parked descendants, does not
close or spend their attempts, signals asynchronously and reports how many
are interrupting. Run cascade retirement on the existing async executor
without joining release on the requesting path. Only a synchronous
application edge drives release with its application executor. Release
failure is a retirement fault. Explicit headless exit stops jobs and joins
releases under shutdown's shorter bound; expiration reports cleanup failure
without aborting its owners or closing reusable admission. An interrupted
child keeps its attempt without a seal, result or failure. Release advances
its locator.

Record each target's anchored interrupt intent before it takes effect.
Anchor it to the exact attempt and whether owner/park made it effective.
Replay must not infer effectiveness from live state or change another node.
Close likewise anchors recovery holds/refusal, current seal and
whether live release defers it, and its stamp, per target even without a tool
id. Replaying a pending seal derives sealing, not redispatch.

Ordinary mail resumes an interrupted child on its same attempt and new turn;
followup instead supersedes. If the cancelled turn is winding down, redeliver
the same envelope as Start after unwind. A slotless bound turn without a
releasing waiter fails closed into recovery, not a wait. Register a waiter
before exposing the bound turn; an unbound but starting slot waits normally.
One 60-second send deadline covers claiming, waiting and retries, including
the exclusive resume reservation. The deadline starts when the send claims
mail; check it before renewing a resume reservation. The first available
sender takes Start; others deliver into that turn as followups or take over
if Start was not admitted. Claimed mail is not silently included in the first
Start; unclaimed unread mail can ride it. Delivery racing another terminal
uses section 5.2. A definitely refused redelivery replaces its receipt with
that refusal, not a successful disposition.

If expiry finds no bound turn, refuse terminal and settle mail read; mere
expiry is not proof of Start refusal. If another command's turn is not live
yet, preserve admitted receipt and unread mail for its waiter. A
pre-submission cancelled/expired followup opening uses the guarded withdrawal
in section 14.3; a failed withdrawal preserves the started attempt or holds
an unbound opening before settling mail. Ordinary cancelled sends keep unread
mail under original receipt. Uncertain cancellation during submission retains
opening and unread mail under recovery. Never expire a submission in flight:
observe bounded admission, including a late accepted Start. Provider
cancellation without a host interrupt is a cancelled failure, not a resumable
park.

Close permanently ends the node and descendants but retains rows and sealed
candidates. Unresolved session recovery remains recovery-required: ordinary
close or followup cannot clear it. Only a remaining inspected VCS hold or
terminal recovery refusal can close directly (sections 4.5a, 14.2). Closing
the last child leaves live idle delegation. Only stop-all stops delegation
for the current root turn; spawns refuse `grant_denied` while the tree is
terminal. The next explicit prompt restores delegation after pending spawns
and active descendants retire. Recovery holds need not run to lift the
stop. Keep roster, epochs and rows.

## 10. Capacity, quota, and usage

### 10.1 Refusal precedence

Check direct-child slots first. Finished undelivered children still hold
them; delivered and inactive, closed, recovery-held or explicitly abandoned
children release them. Dormancy derives from settlement and delivery, not a
new status, and releases the tree-wide slot while retaining work. Followup
reactivates slots and checks bounds before opening. Running-set capacity
excludes root, lists running children and never queues spawns. The node bound
includes root, active/undelivered children and unresolved recovery; the
attempt bound resets per root prompt and excludes abandoned turns.
Configuration bounds and defaults live in code (chapter 07); out-of-range
writes refuse with the key, not a clamp; tree API cannot raise them. Clamp at
epoch finalize as defense in depth and advertise effective node/child
ceilings.

A host upgrade admission hold (chapter 02 section 4.6) refuses spawn, Start
and followup with `capacity` before admission; nothing is minted or
delivered and running turns continue. Loss and handoff continuations are
not held. The requester retries refused work after the rollout's outcome
wake.

Product-home low storage (chapter 02 section 2.2) is not running capacity.
`storage_low` carries no running set; interrupting children, deleting
files or model-side retries do not remedy it.
Subordinate child admission leaves the root its own last reserved band under
each shared runtime-store bound: children stop at the limit minus two reserve
bands, each rounded up (chapter 01 section 5.2). Probe before template
resolution and freshly before bind. Past the mark refuse spawn without mint;
report the bound and root vs child marks. Start and followup refuse before
admission, nested calls get catchable Backpressure, running turns fail at
their next ordinary write as Session failure, not recovery-required. Exact
reads and recovery/settlement bypass the child new-work restriction; root
retains room for turn, compaction and cleanup.

### 10.2 Blocked and failed attempts

A closed placement is not a model failure. Network reachability alone is not
runner readiness. Check placement before preparing mail and again at
reservation and bind. Placement holds have no default expiry. Fixed refusal
or unknown outcome uses unpaid recovery and defers unavailable seals. One
continuation planner/gate serves both roles. Only canonical kind, phase and
retryability qualify: transient transport/timeouts/unavailability/incomplete
response or short retryable rate limits; no unknown/permanent disposition or
possible provider-hosted effects. Risk of duplicate inference/billing does
not by itself bar a new instruction, never original request replay.
Connection or authentication transport waits on exact-route credential-free
shared reachability with bounded backoff but no wait expiry. Others honor
clamped retry advice or default delay, including unprobeable routes. Cancel
one waiter; last subscriber stops the probe.

Root budgets per user task in memory; new input/reload cancels pending wait.
Child Resume decisions persist per attempt, with exact round identity and
original failure, before projecting the failed terminal. Keep the
attempt/assignment/token, canonical failure, running jobs and unread mailbox.
Require turns left and recheck owner, gate and cancellation at readiness;
lost owner releases without settling failure. A refused or exhausted
continuation settles original failure and partial work. Do not spend another
account's quota without user instruction.

Provider quota and nonretryable or at least five-minute retry-after limits
block the attempt, fail the node and report exact account/reset when known.
Short retryable rate limit is an ordinary attempt failure. Turn ceiling
blocks, keeping partial work. Project diagnostics from canonical
phase/status/code and sanitized cause/attempt count, never a separate
authority.

### 10.3 Usage

Expose only measured per-attempt elapsed time, turns, calls and tokens. Never
place cost, quota balances or subtree rollups in prompts; client views and
telemetry are not recovery authority. They do not change context occupancy.

### 10.4 Per-account request budget

Root and descendants share a process-wide FIFO request budget per exact local
account, sized from home at launch; distinct local names remain distinct even
upstream. Acquire before operation deadline, hold through response stream,
never during tools. Compaction counts. Full budget queues rather than
refuses; emit one queued observation. Cancel, close, shutdown or lease loss
withdraws before taking a slot.

Native login wait releases the slot and reacquires FIFO after readiness;
neither wait spends the operation deadline. Keep the same running attempt and
undispatched request, not another failed terminal or Resume. One
admission-owned projection supplies all faces. Use the known exact account
for safe login advice, never as authority or to rewrite retained updates.
Mail can still wake through normal queue; cancel or changed identity follows
chapter 01 section 5.4.

## 11. Code Mode cells and the per-cell budget

Native, JS and Python cells expose only granted nested topology names. One
host dispatch gate counts spawn and fresh-attempt followup, not waits,
ordinary mail, submit, management or adoption. Identity includes caller,
evaluation operation, interpreter generation and cell, not nested sequence,
call id or depth. Charge before request dedup and tree capacity. Exhaustion
(refused also on poisoned budget lock) is an ordinary tool error with cell id
and count, allowing management of already started work. Freeze the fixed
ceiling with the epoch; absent legacy field uses ceiling without rewriting.
Bound retained counters by LRU. L0 never counts topology calls. A cell replay
journal can describe nested return values, but topology identity still
deduplicates effects.

## 12. The copy shim

The hosted workspace supplies its required process prefix explicitly; the
facade validates its canonical path and opened identity at spawn. A known
copy missing the fence refuses even at construction. A login shell reapplies
the prefix after profile scripts, preserving base PATH, not containing
profile execution. Discover the real binary without recursing into another
shim; atomically install the shim. Reclamation accepts exact current and
immediate-predecessor renders, not modified files; install only the current
render.

The Git fence refuses repository/worktree redirection, initialization or
worktree creation, escaping clone and paths outside the owned copy, and
explicit config bypasses. Resolve paths including uncreated tails without
symlink or parent traversal. Parse actual command once after globals; refuse
guarded abbreviations and check attached, clustered and environment config
forms. The exact command/option inventory lives in the workspace shim.
Protect all sibling worktree branches, not just those named by this tree.
Fail closed on prohibited local mirror or stdin modes. Protect tree pins,
launch and sibling branches and other worktree metadata against ref writes,
deletes, renames, fetch/prune, and push/send-pack to the same common git
directory. Resolve local named remotes and effective configuration first,
including mirrors and refspec wildcard destinations. Reads of pins,
own-branch work, genuine remote pushes and pull requests are not barred.
Protect shared stash and destructive object/worktree/reflog maintenance,
including explicit immediate expiry; read-only probes and ordinary named
reflog expiry can pass. A later non-dry-run option wins over a dry run. An
unknown owned branch cannot grant another branch or proof of managed
coverage.

A JJ copy's Git shim allows only help/version, not launch discovery. Supply
the neutral discovery ceiling (chapter 01). The JJ fence admits only known
builtins and frozen default aliases, refuses clustered/glued short options,
repository redirection, alternate mutable operation, init/undo/redo and
config weakening the fence. Require real copy metadata and no nested or
linked repository. Repo-wide command groups allowlist subcommands; historical
operation selection allows only reads. File track admits explicit existing
nonsecret filenames only, not directories, filesets or implicit scope. Other
user settings apply. Inject the recorded base, make all but owned descendants
immutable, and deny secret auto-tracking. Construction verifies tree row and
exact base pin; refuse missing provenance. A copy moved off base still
regenerates its fence; seal records that ancestry fact from the pinned
snapshot and explains that the candidate is whole-tree content.

These are guard rails, not a sandbox. Basename bypass, alternate discovery,
aliases, hostile replacement, uninspected configuration/indirection, other
commands and implicit maintenance can escape lexical guards. Host-level
process authority remains (chapter 04 sections 2.6 and 2.7).

## 13. `on_mint`

Only a fresh actual mint runs the trusted template's shell hook, once,
unlocked in the new copy. Clear inherited environment except PATH/HOME; apply
template env only here, then override with launch path, the parent path
captured at planning and the tree-scoped copy identity. Ambient credentials
never reach the hook; its declared env and context never reach ordinary tool
calls. Use a bounded process group and private captured output; timeout kills
the group. A nonzero exit or timeout records a durable, replayable
`mint_hook_failed` refusal with bounded output, fails the node and queues
copy removal. Remove the copy only after acknowledged discarding reservation;
unsaved reservation or failed cleanup retains it under recovery. Hooks, not
host ecosystem policy, can prepare caches.

## 14. Persistence, reopen, and recovery

Tree and product session intents, feed-derived views, and external-effect
records share `product.sqlite3`; runtime authority remains in the facade's
session store. The product's account choices and root continuation inputs
belong to chapter 02 sections 2.6 and 4.4.1. Retirement summaries and archive
receipts survive runtime deletion but do not grant checkpoint or move
authority; tree deletion removes them.

Product and tree handles for the same physical file share one writable
connection. In-process contenders wait on its mutex; busy refusal comes from
external SQLite contention past its busy bound, not another handle. Hold it
through commit, never through runtime or workspace I/O. Tree writes use WAL
and full durability. Compound batch and switch saves use the same transaction
for both domains (sections 8 and 14.3). The common schema validates exact
version, shape and DDL fingerprint; older in-generation revisions require an
upgrade by the stopped-store owner. An ordinary open cannot apply it.
Generation cuts follow chapter 00's persisted-version rule and chapter 02
section 2.5. Integrity and foreign-key diagnostics belong to doctor, not
ordinary open; writes enforce foreign keys.

Save proves custody, CASes the tree revision and writes only its changed rows
in one immediate transaction. Only an absent tree requires an initial insert.
No unrelated tree changes that revision. A baseline is reusable only for the
exact stored revision and custody grant; loads refresh it and
missing/stale/refused/ambiguous images rebuild from current rows.
Release/delete/break-glass drops it. Quiet saves do not commit a WAL change;
crash outcome is old or new. Refusals identify static phase and SQLite
category without backend text; failed commit is ambiguous until durable
reconciliation, not license to guess a locator. Imports, GC, recovery and
view repair all use fenced save/delete, not raw codecs. Custody-only and
schema admission operations do not edit tree rows. Fenced delete CASes the
revision and removes custody with the tree; ids are never reused. Memory
storage follows the same custody transition law under its lock. Each row has
at most one in-flight status. A node seals and a workspace adopts; neither
status appears on the other kind of row.

**Custody.** One claim per tree records a process instance/fence, distinct
from the stable home identity used for runner pairing. Bind that home
identity and share the instance with runner leases; identity read/create
failure refuses opening. The first bound process identity remains fixed,
including an already-taken unbound identity. Custody may precede tree rows
and is not replaced by a save. Absent/released claim advances fence; holder
re-take reuses it. Another process refuses with typed holder evidence unless
a sealed exact-holder/fence gone proof authorizes takeover. Renew, prove and
release compare held identity and fence atomically. An exact repeated release
is idempotent; old claims never act after supersession. Holder elsewhere and
not-in-custody are distinct refusals. Concurrent takes by competing processes
serialize and exactly one succeeds.

Liveness is not a runtime lease. Hold an exclusive, close-on-exec instance
lock privately beside the database for the process lifetime. Takeover
requires same-machine lock acquisition on the exact non-link inode. The path
must still name that inode after the lock; elapsed time, a missing path or an
idle runtime does not prove custody ended. Serialize probes so they do not
mistake their own locks for a live holder; confirm a held result under the
probe policy. Sweep free instance locks only when unreferenced by held
custody, checking after acquiring the lock. A directory read can report a
holder unless proven gone. Break-glass release warns and keeps last
holder/fence, refuses a proven live local holder and permits unknown or
remote; next take fences the old owner.

Only the holder materializes nodes. Take before load/bootstrap or attach
publication; a nonattaching root or child can only load existing valid rows.
Hub and driver share the process claim, with last release winning; failed
attach releases its share. Non-driver writes use that claim or a temporary
one. If releasing the claim fails, the record still names the live process
and its next take rejoins that claim. A refused take cannot save or attach.
Offload drop release; if it cannot run, liveness protects the record until
exact takeover. Postcommit notifications are advisory, outside writer lock,
possibly out of order; renew-only changes do not notify. Reconcile missed or
stale images by read-only revision/custody checks.

Keep the hub while any root/runtime is resident or a child is live, starting
or retiring. Root dormancy alone is not release. Only successor handoff of a
rebind (including unresolved Switch attach) can detach the last root without
retiring children: then watch for whole-tree dormancy. All other last-root
releases use joined shutdown, including quit, open failure,
fork/new/switch/recovery, idle release and shutdown-latched handoff. Quit
drains prior handoffs too. A hub brought up without a root attachment has no
dormancy watch and stays until a root attaches/releases or process exits.
Drop the hub entry first, then custody after the last writer; planned handoff
releases the driver's share explicitly even with a cut-short task. Later
writes from that driver refuse; exact runtime lease still guards the child
and the next host retries its reopen. Takeover runs the same recovery law.

Operator terminals are not occupants, jobs or usage. Terminal registry pins,
including discovered surviving-runner pins, mutually exclude coverage checks,
cache trim and removal over overlapping paths. Hold that admission through
the actual effect, including transferred ports. Offline or unknown pins
survive while known to host or runner; an empty replacement inventory does
not clear them. Combined loss is not cleanup proof (chapter 04 section 2.9).
A read-only child transcript can fall back to an unsaved fold on a busy or
full projection write. The fallback does not advance the saved cursor.
A child conversation whose node has no active turn and is not sealing, or
whose node is gone, saves no open turn: such a fold is served unsaved, and
each tree save and host start delete its views that still hold one. The
read-only handoff prefilter names interrupted handoff candidates without
opening trees or taking custody; verify exact head, command facts and turn
limits before materialization.

### 14.1 Reopen

Restart is release and recovery, not reversible step pause. Stored
`restored_paused` and `interrupted` tree admissions read as live; do not
write them again or emit the reserved step-held refusal. Use
the exact saved session's evaluator/bounds, not current installation or
parent artifacts; fresh binds clear inherited reopen pins. Root lease-free
projection precedes exact open and repeats once on stale head (chapter 02
section 4.2). Child can adopt the store-named head once with its own exact
artifacts and output bound; another stale answer refuses, not a lease wait.
An artifact lookup never repairs a checkpoint. Projection debt alone never
fences a current head.

Placement holds do not survive host loss. Defer exact recovery of an unready
node without blocking other runners. Readiness retries unpaid obligations,
not model calls. A child on the same runner still needs readiness. A pending
transient Resume comes only from immutable decision plus exact failed
terminal, even before its projection; no decision means ordinary failed
settlement. Reenter readiness with the original round command id, prepared
text and batch. Already accepted commands do not replay. Hold a cancellable
startup reservation; interrupt, close or shutdown releases it.

Runner seal reservation with no dispatch stage proves unstarted debt:
reconstruct ticket and wait for the saved runner, and destination for
carry-back. Persist stages before dispatch even if routes vanish, per actual
runner in mixed batches. Other unresolved seals are ambiguous. An exact
verified carry-back apply is the exception: verify candidate/base pins,
immutable tree and history, never resnapshot, and carry only if destination
ref is absent. Unstarted work queued for the effect driver is not consumed by
housekeeping; a dropped batch transfers to a release owner, and
unacknowledged revision requeues unrun work. Recover routes from saved
placement, never by guessing a local path. Local reservations do not prove
absence of dispatch.

Anchor orphaned seal/adopt/remove faults at the affected node's cursor (or
recorded seal anchor / latest applicable anchor, else zero). Fault nonclosed
occupants and, for a landing, the recorded adopter unless already closed, not
an intermediate copy owner. If the record has no adopter, use the copy owner.
Removal does not fault the copy owner merely for owning it. Fold after prior
finalization/cancel; recording does not mutate views. Root gets a fault
reason, never a child recovery hold; old root recovery status reads running.
Keep unknown VCS effects for inspection, not blind replay.

**Lost owner.** Never rejoin a turn after custody take. Mark a proven parked
running child interrupted on the same attempt with owner-lost cause, keeping
descendants and surviving jobs. Require an open unsubmitted attempt with a
session, no active/bound turn, and already-spent turn evidence (including
accepted command or saved transient decision). Unstarted spawn/followup is
not park. A parked child with an unfacted wake or mail Start is both marked
and owed exact recovery. Bound/active children, interrupted children still
bound or with unresolved commands, and unresolved sessions are subject to the
recovery passes. An owed child takes no new turn; mail waits durably, but
interrupt still applies. Operator child mail and interrupt use root scope and
sender identity, not a larger operator peer set. Rebuild the owed set from
durable rows at each custody take, not deleted views. First root attach runs
owed children descendants first before the root's first open; that open adds
a background pass. A child is exclusively held during each recovery.

Exact child open closes a decision barrier or promoted pause as abandonment
without deciding the effect. If runtime instead restores Working, abandon it
under the cancellation bound, finalizing hosted baton in the terminal. Use
ProcessLost, or Interrupted for planned handoff; use the claim's abandonment
note, not operator cancellation. An unsupported queued-root closure falls
back to plain cancel with a warning. Preserve already accepted
assignment/mail as read; continuation can act on them, not repeat unknown
effects. If the lost command advanced past a prior interrupt, anchor loss to
that newly lost turn. Before projecting the resulting feed, save the anchored
interrupt, release the session, then project, withdraw unfated nonaccepted
commands and clear bindings proved released. Settle owed last. Refused open
leaves a fault and debt. If a crash splits these steps, exact keyed intents,
feed facts and unresolved commands drive the same result once; a rebuilt view
applies the law in place. The host does not invent another node, attempt,
result or seal. Settled/submitted attempts without a lost turn and exact
local finalization debt use section 14.2.

An owner-loss lease fence requires exact session, branch, turn and checkpoint
and typed OutcomeUnknown with no model/tool origin, proving active lease
expiry/fence supersession. Transient renewal refusal needs coherent
same-domain expiry proof. Clock or storage uncertainty, invalid requests,
text diagnostics and unrelated admission/recovery faults are not consent.
Record owner loss only after exact recovery and prior child-owner release.

**Loss continuation.** Recovery costs no inference. A held child is
interrupted under the latest owner-lost or handoff intent for its current
open, unsubmitted attempt. The child has turns left, is not closed and has no
later turn or decision. Anchor to latest accepted turn or the interrupt when
none is retained. Spent attempts cannot continue. Close, later interrupt or
explicit later admission ends the hold. Ordinary mail/plain followup cannot;
acknowledged parent followup supersedes rather than resumes (section 5.3).

Persist one exact decision before dispatch, namespaced by durable tree,
child, attempt and stopped-turn/command anchor with cause/generation and
round. Use existing stored command id (including older encodings). A refused
save grants nothing. Pending exact unaccepted consent retries the same id and
stored text/batch; a facted decision never dispatches again. Owner-loss
marking preserves pending continuation; if hold ends, withdraw its unfacted
command with mail unread. Recheck at reservation and bind. If admission won
before refusal, cancel/release the exact turn, do not install a binding, and
settle its batch from its fact. Acceptance clears only the interrupt that
authorized it. Running continuation is a new instruction using unread mail
and the same assignment, spending one turn; caution about uncertain
owner-loss effects, never replay.

In hold mode wait for operator Resume; in continue mode recover then continue
once. Unset means continue under the serving host, hold embedded. Planned
handoff continues under either. A continuation that itself loses ownership
holds even in continue mode. Existing pending consent retains authority;
operator Resume does not duplicate an automatic/pending continuation. A
root/group Resume resumes every held child and the root and releases restored
queue drain. The host configures policy before custody recovery and at open.
Completion of a pass reports remaining held children in one live notice, not
saved state. Readiness gates paid admission and is not consent. Child consent
persists before placement deferral; root Resume before placement is
process-local until its decision/queue admission boundary. An already
prepared delivery remains driver-owned.

Loss sends no result. In addition to await rows, the next applicable parent
command names lost children and held/continuing state in bounded host
notices, once per generation, never handed-off children. A root wake without
mail does not take the notice. Count only notices committed with room in a
command; exact resubmit keeps those bytes. Refusal does not lose a notice and
next generation can describe children still interrupted.

**Root loss.** Find the last root terminal with no later accepted root turn,
scanning from the earlier of the view cursor and latest accepted turn-start
anchor, not steer/control or unaccepted queued input. Restart scan at
retention if necessary; do not infer a pruned terminal. After projection
through its exact abandonment or proven lease-loss fence, record the anchored
root interrupt once, even with no tree. Until then leave it to the next open.
A held root remains promptable, with restored queue paused; waking
mail/processes are not consent. A new accepted prompt after loss ends its
hold. Record consent under a session-namespaced loss-anchor id; existing
decision uses its stored id. Only verified ownership by another session of a
legacy globally colliding submission allows a new recorded replacement round,
without editing or withdrawing the other session's submission or runtime
command. Record the replacement decision and displaced id before preparing
work. Reopen uses the highest round for that loss; ambiguity refuses.

Root preparation uses one pending host-instruction queue item, asking to
continue and check uncertain effects, never replay. Pending decision without
a submission prepares again; one with submission retains the exact item
across restart. Facted work does not re-dispatch; if its turn is lost, that
is a new hold. Preparation refusal may write a diagnostic bound to this
pending id; it pauses ordinary waking only while that command is pending.
Admission, rejection, Stop or replacement retires the diagnostic without
replacing an independent pause. Acceptance supersedes only this loss's
recovery pause. Explicit Resume, eligible automatic open or a pending
decision can dispatch, not offline session recover. Record the loss,
decision, submission and runtime command in that order under exact
identities, so each crash boundary converges without repeating admitted work.

**Planned handoff.** Only releasing host writes handoff on reload or planned
stop, including same-key restart. Consume the armed request on entry, not on
success. Cancel a busy root under the host cancel bound; unsettled
cancellation disarms handoff and leaves ordinary owner loss. Project each
child's feed to tail before writing handoff for running or parked children
with an accepted assignment; exclude unadmitted startup, held losses and
nonresident roots' trees. Handoff root only after its admission is applied,
using the same scan start as loss so later steer does not hide it. Missing
proof reports failed publication after cleanup. Anchor past admission, once
per turn. Publish interruptions before release. Join children deepest-first,
siblings concurrently under one shutdown bound. A cut-short planned
retirement keeps the handoff row and issues a warning, not a joiner-written
fault; completed errors still fault, and the owner retains its own deadline.
Plain quit that cuts it short fails. A failed handoff save grants no
automatic continuation. Unsettled rows remain for the next owner; a later
lost continuation is not the same handoff. Daemon jobs use their own
retention. At state-key cuts migrate settled roots offline; imports start
fresh lines without old child, job, journal or workspace-effect authority.

**Stop.** Record causes (operator, parent, cascade, stopped, owner_lost,
handoff) with exact interrupt. Anchor operator root cancel before dispatch;
retry a refused record once and report a nondurable cancel if still refused.
First root interrupt for that turn prevents later loss/handoff supersession.
An operator interrupt of an idle root records no root interrupt and keeps
the held continuation. Only Resume, a new accepted prompt or a whole-session
Stop ends it. A whole-session Stop
suppresses wakes first; interrupt running/held/unstarted-startup children,
excluding children already ending after rejected wake. Do not replace an
applicable stopped child with handoff/cascade absent a later admitted/bound
turn. Root record is the commit point, anchored on active turn or
held/pending loss, never an already applied terminal. Withdraw a pending
continuation's item, stop jobs and pause queue drain; later admitted root
turn lifts suppression. Busy turn signals children without joining; idle
joins under the release bound, waiting until a workflow exits. Idle stop
joins tracked recovery before taking daemon-stop leases; failure still
records stop and signals cancellation, reports failure, and skips only
still-owned lines. Keep only unjoined handles for retry, consume each
completed handle once. A child release timeout alone after durable stop does
not undo it.

Only the serving host resumes stopped daemon cleanup after re-adoption and
journal recovery, before serving. A recorded child stop gives a retiring
or lost owner a bounded chance to release or lose its lease. Wait without
runner authority; transfer only under the fresh head lease and key the
stop to its durable intent (child's current attempt and locator).
Attempt each line despite other refusals; never follow an old record to a
successor head. Retire older-fenced process ports after success, not newer
ports. Held child jobs can transfer through ordinary release, not stop
without a stop intent. Idle daemon handoff does not rewrite a previous turn's
cause. Reply after durable stop, wake requesting connection before notice. A
crash before root stop commit is loss; after it no continuation until new
admission.

**Commands.** Child Start, wake, corrective and mail operations project
acceptance before binding or acknowledging (section 14.3). CommandAccepted
binds its named attempt exactly once; an already different binding fails
closed, cancels/releases the extra turn and holds recovery. Terminal is the
only authoritative end of active binding; a late send cannot revive it.
Acceptance acknowledges the batch even if an interrupt or close has already
settled the node, but does not bind a new turn there. A definite unrecorded
refusal withdraws the command with mail unread. A turn with no admitted tree
command stays for recovery. Child Start projects through its command
acceptance and a waiter through its terminal; later committed records do not
extend either prefix. If retirement is publishing a release page, the waiter
first joins that retirement within its deadline so those observations do not
race. Before wake, project tail and settle older unresolved commands. If a
mail delivery's reopen or tail projection finds an accepted turn with no
terminal, cancel it and mark the child for recovery, then fail closed with
the mail unread for the continuation or next wake. Duplicate projects to the
tail first. Retained acceptance stands; if it is absent, positive feed
retention proves consumption and a zero retained boundary is an integrity
refusal. Reclaimed also proves consumption. A consumed command adds neither
inference, a turn binding, usage nor a nudge. Retention markers for all
unresolved commands survive cursor catch-up, views deletion and crash; retry
exact marked ids before fresh wake. Settlement clears only that command's
marker and acknowledges only its batch. A consumed wake id is skipped, not
counted as a spent turn.

### 14.2 Settling `recovery_required`

Settle session before workspace. Closed intent survives retirement failure
and seal completion; show unresolved node but keep attempt closed. Once
resolved it stays closed with original timestamp/output and no new result. An
already-ended attempt with only uncertain retirement can complete quiescently
with durable submission. Proved exact nonlease finalization debt on the
submitted bound turn can complete likewise, even if active view was cleared;
never publish a second runtime terminal. A live recycle without submission
can settle `turn_abandoned`; successor without a settlement may keep an
interrupted attempt without owner-loss cause. A subsequent fresh followup
requires `acknowledge_recovery`; ordinary mail does not start it.
Unproved/lease fences, restored/actually abandoned turns and canonical
failures do not grant submitted success. Apply section 14.1 to lost turns.
A recovery settlement that fails the attempt leaves the node idle;
followup and close then work as for any failed attempt.
Abandonment evidence already proves successful reopen; otherwise require a
quiescent exact head. Probe or release failure is distinct from open failure;
project evidence even on failed release, retaining unresolved retirement.

One exact recovery decision joins only the unresolved attempt; first
settlement wins. Ordinary replay, close or workspace completion never clears
session debt. Retirement can annotate a stopped attempt without changing its
outcome; binding clears only its matching materialization failure. Finalize
exact terminal evidence wins over Park/Nudge, not an already settled outcome.
A pending close or seal outcome does not erase a session obligation. No
recovery of a replaced attempt; fence both settlement and final receipt.
Report final state after acknowledged effect completion, not transient
sealing. Previously unpushed terminal failure may seal resolved partial work
and push once. Distinguish abandoned conversation result (not replayable)
from retained uncertain workspace changes; derive one bounded abandonment
report.

Exact open abandons restored Working rather than rejoining; required executor
evidence the host lacks refuses. Missing locator replays only deterministic
admitted create. Inspect exact accepted creation before compiling;
authenticate immutable genesis and use its saved evaluator, job/output bounds
and identities. A moved-past-genesis create is not reconstructed. Only proven
absence permits new binding with current inputs, as ordinary new work, not
recovery reserve. After a binding refusal or a definitive create refusal
other than storage or a held lease, repeat the exact accepted-create lookup.
If it still finds no session, settle as `spawn_refused` and unmint, not
seal. Binding refusals include transient account-readiness and catalog
failures. The child is listable, waitable and closable, but not re-taskable.
Storage and lease refusals on create are retryable and do not settle.
Refused open may advance the canonical locator; it does not publish a
separate tree locator view.

Committed abandonment/closure feed settles recovery; quiescent verified head
without the exact terminal interrupts with no claim that nothing was
abandoned. Only exact open/release or never-created proof supports a host
settlement intent when no fact suffices. Refused publication leaves
cursor/acknowledged state intact and reports storage, not VCS ambiguity.
Completed but unpublished effect result stays in memory for explicit retry
without rerunning it; include seal diagnostic if it also failed. Reopen
reconciles only durable evidence. Dirty revision alone does not select a
child for recovery.

Reopen does not retry ambiguous seals/adopts/removals. Interrupted conflict
pin without a row may be replaced by an explicit new adopt using the
unrecorded ordinal or removed by orphan maintenance. Once session debt
settles, remaining workspace ambiguity still holds the node, surfaced as
workspace recovery; inspect before closing. Any failed retry of an
interrupted adoption keeps the `adopting` row and recovery hold. The
operator inspects the target before closing; the copy and its provenance
pins remain until tree deletion. A failed seal itself reports
unavailable with inspect/close, not interrupted VCS or success. A closed
copy's removal may retry through section 4.8.

Operator retry (section 4.5a), acknowledged parent followup and background
passes share exact recovery. Passes select owed first, then unresolved
sessions; skip held/live/startup/releasing targets and live waiter recycle.
Ordinary passes do not wait for a lease. A live recycle owns the child from
before slot removal through publication and may wait out its lease. A guard
releases that claim even on abort. Start passes on first custody attach/open
as above, returned startup/retirement needing recovery and explicit or
next-prompt root recovery, not every open. Track/join them under shutdown;
host loop does not await them. Report once per requested pass with typed
refusals and actions; an empty explicit request reports nothing to recover
immediately. Bound-but-absent session/branch refuses an open child, but
absent closed child with intact fold is silent. Deleted folds and other
blockers still report. List includes unresolved rows even without completed;
while claimed show recovering without remedy, otherwise distinguish
not-yet-started, terminal refusal and VCS hold with the appropriate
close/inspect guidance.

After confirmation and archive fences, explicit deletion can abandon all
recovery obligations including descendants. Anchor exact attempt, bounded
diagnostic and stamp; fold failed recovery_abandoned attempt and closed node
without session reopen, result or VCS replay. Late outcomes cannot replace
it; resume deletion preserves this decision and removes workspace records
only when deleting tree. This is not successful recovery.

A read-only diagnostic reads exact tree rows and runtime checkpoint as
separate authorities under schema checks and a consistent snapshot. Follow
bounded cycle-checked lineage; error is not absence. The diagnostic does not
run a writer or apply the reopen law. Quiescence alone does not establish
retirement.

### 14.3 Intents, views, and the tree projector

Plakous feed facts are session authority (chapter 01 section 5.11).
The tree persists immutable requests/decisions, rebuildable views and
external-effect records, not another runtime log. Code owns the SQL row
and payload inventories. In particular:
- Genesis/epochs, spawn identity, binding inputs and grants, attempt schema,
  token and predecessor, mail and prepared commands are intents. So are
  exact submitted output, wait and operation receipts, and anchored
  followup, interrupt, close, finalization, failure, continuation, recovery,
  settlement and abandonment decisions.
- The exact child create association is an external-effect record, never a
  mutable locator; movement within the line is a feed-derived view. Node
  status derives from the current attempt, interrupt and close intents, and
  seal and workspace records. A child stays `pending` until its session's
  `Created` record. Current attempt/schema, turn binding/active flag,
  outcome, timing,
  usage, candidate association, mail disposition after acceptance, command
  facts, continuation and nudge counts, and cursors are views of the
  respective inputs. Retirement release derives from the session feed.
- Workspaces, VCS/hook state, candidates, archive evidence, rescue and unpin
  ownership, stage records and effect reservations are external records.
  Their captured outcomes join as ordered intents, never inferred from
  current workspace status. Runner bundle ancestors are bounded advisory
  effect records: loss of one only makes a later bundle larger.
- Custody is ownership, not tree content. A pending epoch binds exact
  snapshot bytes/digest to its one switch workflow before runtime publish;
  open settles a published successor before compiling tools, and withdraws
  unpublished pending switches. Strict keyed codecs check identity/digest
  and reject unknown input; encoding changes follow the persisted-version
  rule (chapter 00), not permissive parsing.

Live startup, turn, retirement and wait claims are not views or fold
evidence. Interrupt and close consult live ownership first; the projected
active-turn view is their fallback after restart. Run-until-idle also
observes live ownership: an idle view never ends a run while a child owner
still holds live work. Publish intent before deriving consequences. Publish
fenced consequences before dispatching effects unlocked, then publish effect
results before dependent work. Refused first save changes no view; refused
consequence restores acknowledged inputs/views, cursor, usage and effects,
preserving ownership changes made before the boundary. Bind startup, register
turn waiters and unpark on reopen under the tree lock before taking that
rollback snapshot. Tool consequence refusal stores a failure receipt on that
restored tree. Workspace generation changes stay row-local in folds.
Shared Read/Grep generation counters derive from those rows only after an
acknowledged save, never from a scratch or refused fold. A seal or adoption
cannot dispatch without acknowledgement.
Effect ownership is exact to the attempt and dispatch; a completed or
empty/failed seal consumes it. The result-effect fence outlives envelope
pruning and even a capacity-refused push. Replaying an outcome never
dispatches it again. Recording cancellation or materialization with submitted
output refuses a recovery-required recipient before inserting the intent.

**Followup withdrawal.** Only the original send and definitive non-start
permit withdrawal. Reserve startup and own the exact session through its
feed-tail read and CAS. Tail and tree cursor must equal opening anchor; any
intervening feed record (even rejection), binding, other command/intent or
effect refuses. In one save remove opening, opened attempt and its own
unfacted Start, restore captured fields, settle opening mail read and record
refusal. Withdrawal is atomic. Uncertain submission retains the opening and
unread mail under a materialization hold. A refused withdrawal keeps a
started/stopped outcome or holds unbound work before marking mail. A later
exact quiescent recovery without Start/interruption evidence keeps the opened
attempt interrupted under owner loss, with its still unread mail ahead of
later work. Only the opening's first acknowledged effect can reactivate an
adopted workspace; replay cannot overwrite a later adoption.

**Fold order.** Anchor each decision to the agent's current session cursor
(zero before allocation) and immutable insertion order and stamp. Fold by
anchor, order and id. Each fold applies only its own agent's intents;
ordinary receipts have no anchor or order. New views start at zero, deleted
views are unstarted. Install a record's position privately before deriving
its facts and effects; apply its anchored intents before next record. Lift
pending seal views after each intent; same-anchor batching cannot change
outcomes. A settled seal never changes an earlier Finalize or cancellation
join. Decisions join exact attempt including historical ones; only
current attempt changes the node/reserves effects. Scope materialization
failures by bind generation and only clear the named failure; unresolved
release/close/adoption or VCS debt survives. Seal faults/stamps come from
recorded outcome and fault notices from captured diagnostics, never wall time
or late external state.

First-applied effects retain a durable once fence across deletion/replay.
Close cascade captures exact descendants at each cursor under its own attempt
fence, even when empty; parent applier never writes their views. Drain target
folds before publication. Their work list is not fold state or evidence, and
a refused save restores it with the views. Appliers never create another due
intent for the same agent. A first cascade with any deleted descendant
refuses without partial effects, including below stopped nodes; rebuild
descendants first, and fold newly eligible ancestors in that save. A semantic
consequence refusal leaves no partial consequence but records the refusal and
advances position; malformed immutable data is integrity failure. Resume
propagates a fold integrity refusal. Restore, workspace-fault settlement
and seal-completion wrappers that return no result log an integrity error
with the agent and refusal. A repeated close of a closed row does not
capture another intent. View deletion does not
authorize live joins; only authoritative-feed or sessionless rebuild starts
them. Rebuild solely from the preserved child allocation, never create, even
behind a restoration-only pause. Lifting that pause does not apply intents.
Ordinary recovery remains fenced until resume. Once replay settles all work,
lift a restoration-only pause as on a quiescent reopen.
Startup folds eligible existing intents before installing a runtime, rechecks
the occupant and dispatches only acknowledged reservations after install.
A startup fold or save error refuses installation as `TreeRuntimeError`
and retains any already installed runtime and recorded debt.

**Feed law.** One pure per-session fold reads exact records, durable inputs
and bounded checkpoint evidence. Bind child allocation before advancing only
its branch locator; sibling branch records do not move it. Create, release
and recovery use that same fold, not bare locators. Unverified stale answers
are construction inputs, not locator authority; an incomplete release fold
reports debt rather than publishing one. Publish cursor and changed views
under the same revision CAS. Skip already applied prefix; unapplied sequence
must be contiguous. On refold/contiguity refusal reread outside locks from
start or exact retained seed to the initial tail and retry once, not a
truncated page. Bounded root prefix passes defer instead (section 4.4). A
second refusal fails closed. The fold must not hold the live-map lock across
evidence I/O. A facade read batch shares checkpoint and pruned-fallback
head loads, loading each branch head at most once per read, plus once for a
`BehindRetention` seed.

Behind retention, preserve unresolved command markers, apply intents strictly
below the boundary first and seed exact checkpoint/locator and any ordinary
bound running turn at retained-from minus one, before boundary intents. The
fold synthesizes no work or outcome. A quiescent or workflow head seeds no
turn. Preserve requested stop/close and genuine unwinding binding. Seed only
when boundary advances past cursor or fold starts; then replay retained
records, not a jump to tail. Reset counters at retention. Both deletion paths
clear the same node, attempt, command, mail and cursor views, resetting
schema/attempt to the immutable chain root before applying openings. Never
keep stopped view outcomes as inputs.

A late terminal/closure read can settle only at its own position; a later
position requires complete scratch refold before publish, never a partial or
visibly cleared view. Matching already-applied abandonment reads are inert.
Emit new usage only for newly applied sequence positions, after acknowledged
save. Refused saves leave cursor and usage retryable; keyed telemetry rebuild
is not new usage. Count each admitted turn once; use terminal commit time for
elapsed/end and provider reset calculation. Read bounded terminal data for
failure, abandonment and exact recovery closure, not ordinary Working rounds.
If pruned, derive only what the fact proves. Live failed-turn fold waits for
the waiter's captured notice (possibly empty) after job stop and rescue
observation; never race past that terminal. Join its immutable notice on
replay. Session checkpoint/cache reads do not grant a second authority.

**Terminal join.** An ordinary child's committed terminal unbinds the turn
but does not by itself finalize the attempt. Key Park, Nudge or Finalize to
its exact turn, attempt and owner-release evidence. Park and Nudge are
exclusive and nonterminal; one immutable Finalize supersedes either and
requires exact terminal sequence/outcome/stamp and recorded turn ceiling. A
late read uses accepted command position, not broad history replay; missing
evidence does not fabricate completion. A durable Resume decision for the
current bound turn releases its binding and suppresses failure, seal and
result while the attempt continues. Its command id binds the agent, attempt
and round, not the host generation. It does not spend a submit nudge. A crash
before that decision settles failure normally. Replaying effects uses the
existing reservation, and never starts another cascade, seal or mail.
Recovery closure may finalize operations/history without a second terminal.

Wait settlement uses exact retained call evidence at authenticated
checkpoint/branch and feed prefix; a pruned history fact cannot roll back an
authenticated committed acknowledgement. Root may join a freshly
authenticated head in the same settlement call; mismatch on subsequent feed
proof refuses, never reuse cached head. Unclosed terminals consult this
evidence as needed. Refused open/release publishes no wait settlement. The
root has no separate wait writer.

Only feed acceptance/rejection acknowledges/releases admitted command
batches. Delivery projects admission before reporting success; the send
return is not an acknowledgement fact. Duplicate settlement follows section
14.1 (ordinary rejected fact is not consumption). A consumed command intent
acknowledges only its own batch. Failed wake names exact undeliverable
nonresult mail; Result stays unread. A terminal/cancelled-unstarted send has
an anchored undeliverable-envelope intent, not a fake command fact.
Projection rebuilds those acknowledgements. On open withdraw root batches
neither named by product submissions nor facted. Exact child create is
section 14.2; VCS and processes have their own owners, never runtime feed
commits.

The root observer follows product node lineage using metadata and verifies
revision before reading durable notice identities; retry an unsettled
revision, not notice bodies. Live progress/faults may update independently.
Tree projection runs at section 4.4's actor boundaries and in topology
operations/rehearsal; not a coalescing background product projector.

### 14.4 Hosted placement (preview)

On the hosted host (chapter 02 §4.8) one tree object owns the tree store
and the product rows of that tree in one storage; a save that changes
both commits in one transaction. Custody is the tree object's durable
generation: one object instance is the only holder, a new instance fences
the previous one by advancing the generation, and there is no process
lock, instance lock or break-glass release. Every write transaction
verifies the current generation.

Hosted SQLite stores large tree values in bounded chunks. The row and its
chunks publish or roll back together in the same generation-fenced
transaction. On reopen the codec verifies and reconstructs the exact
value. An unrepresentable write is non-retryable; a storage-full refusal
can be retried once capacity is available.

Each node's line runs in its own line object, which owns that line's
runtime store, turns and terminal results. The tree object never drives a
model loop or writes runtime history; it projects committed line facts.
Spawn, mail, wait, interrupt, close, submit and adoption keep sections 4
to 9. A topology tool call of a line is an object-protocol request keyed
by line, call and attempt and answered with the receipt of the tree
transition; a retried call returns that receipt. Tree-to-line commands
carry the line's expected head and attempt as receiver expectations. A
command accepted earlier keeps its receipt; a later tree generation
reconciles against receipts and never erases them.

Fork and a rebind that starts a new line seed the new line object from
portable history (chapter 01 §5.10). The tree object first records the
seed (source line, source head and history digest) in a tree
transaction, then creates the line object through its outbox. The
history digest is the facade's seed commitment, which the source line
reports with its export of that exact head: it covers the source line and
head, the replay account and model, every segment identity in order and
each named value's canonical bytes, and not the destination create
operation. The new line fetches the export from the source line and
installs it only when the facade finds its commitment equal to the
recorded digest; it never compares against a value recomputed from the
transferred document. A repeated create returns the existing line only
when every create field is equal. A refused seed or a head the source
cannot export settles the line as `seed_refused`, reported to the tree;
a transient export failure is retried with backoff.

Workspace effects (mint, seal, adopt, refresh, unmint, pin) are runner tree
operations keyed by tree and recorded operation id and issued by the tree
object's host instance (chapter 01 §8.4). Reopen and recovery follow
sections 14.1 and 14.2 on every object wake, rebuilt from storage; an
outstanding message, runner operation or line terminal is reconciled by
its stable identity, never by repeating the effect.

A hosted tree runs its workspace effects on the session's paired runner,
the one its root runs on. `workspace=fork` mints the child's copy there;
another `runner`, candidate `inputs` and a template's `requires_native_mint`
stay refused `mint_unavailable` until copies cross runners.

Each effect is one stage: an `agent_operations` row of kind `vcs_stage`,
named `plak:vcs_stage:<id>`, whose request is the exact `vcs.effect`
payload, an optional `vcs.read` probe, the current step and, once sent,
the runner instance and time of its dispatch. The stage, the status
transition it serves (`sealing`, `adopting`, `discarding`) and a `vcs_step`
object timer commit in one transaction. The object's alarm then records
the dispatch, sends the step as `TreeOperation { tree_id,
operation_id: <id>/<step> }` on a one-shot connection, commits the answer
together with what it finishes (the child's line create, the candidate,
the adopt receipt, the `discarded` row) and removes the stage, and only
then acknowledges the answer. A probe is a `BuildRead` asked once before
the first send.

The alarm is the recovery path; reopen re-arms every open stage. A
dispatched step is resent with `replay` and its `age_ms`. A stored answer
settles it and `InProgress` waits. `NotSeen` from the instance the step was
dispatched to proves it never ran: it reruns under the next step. Another
instance's `NotSeen`, `Spent` or `Expired` cannot be learned: mint, seal,
unmint and unpin rerun under the next step (section 16), and an adopt
faults, leaving its copy `adopting` and answering the adopter
`recovery_required`. An unreachable runner backs the stage off, up to five
minutes apart.

A forked child's line is created once its copy is minted; a failed mint
fails the attempt `mint_failed` or `mint_unavailable`. A child that ends in
its copy goes `sealing`, and its result mail, naming the candidate, is sent
when the seal is recorded; a copy equal to its base records no candidate
and its pin is dropped. `adopt_candidate` probes that the adopter's
checkout exists and lands the candidate three-way; a conflict, a moved
target or a refusal changes neither checkout and restores the copy's
status. `adopt_candidate` refuses `revert` and `accept_conflicts`
`adopt_not_applicable`. `discard_workspace` removes the copy, then drops
the pin of each unadopted candidate and its record. An adopt or discard
parks its call until the stage settles, and the tree answers it as a
parked wait's result.

A followup to an idle child in its own fork refreshes its copy first
(section 6.8) unless `refresh=false`; `refresh=true` to a child sharing
its parent's checkout refuses `schema_mismatch`. The followup is admitted
with room for the report line, then parks on a refresh stage carrying the
followup: its probe is `prepare_refresh` against the parent's checkout,
and a `Ready` plan is recorded as the stage's `apply_refresh` with its
dispatch, before the copy is written. Unchanged, skipped and conflicted
preparations settle the stage with nothing applied. A step the runner can
no longer tell reruns with `recover`, which finishes or abandons the plan
from the copy's exact state; a prepare interrupted before its plan was
recorded is asked again. Once the stage settles the followup is admitted
again and sent, its report after the message in the child's Start and in
the parent's receipt as `refresh`. An apply that ends `recovery_required`,
or fails without proving it wrote nothing, refuses the followup
`workspace_recovery_required`, sends nothing and keeps the copy from
reclamation; a later followup prepares again. While a background job or
process session runs on a line rooted at or under the copy, the runner
answers `prepare_refresh` skipped with `child has running background jobs`
without reading the copy, and the followup is sent unrefreshed.

A copy idle for the epoch's `workspace_idle_seconds`
since its last attempt ended or seal was taken is sealed if needed,
proved covered by `CheckReclaimable` and removed (`clean_removed`); a copy
whose coverage cannot be proved is retained and never reclaimed again.

## 15. Operator topology requests

[Chapter 02 section 4.3](02-plak-product.md#43-topology-and-call-detail)
owns the wire path: operator topology requests travel through Home's
durable outbox to the owning tree. Tree snapshots expose bound facts
without defaulting missing data. Refresh observes; interrupt is this-turn,
close is terminal-subtree, and stop-all closes nonroot work in postorder
(section 9). Interrupt and close of a node are checked against the attached
node's topology grant. This is not a second control plane.

## 16. Hosted tree access and child retirement

Admission owns one child turn projection, receiver, result and exact control
before acknowledgement. One waiter drives reduction and result beside the
actor; a queued follow-up retains its receiver until taken. Terminal/result
closes the read model; a dropped driver returns its source with a gap for
reattachment, or closes if unavailable. An observation attachment failure
never rejects admitted work: reattach atomically, recover pending decisions
missing from the tail, and close at once on a terminal snapshot. A live
source's observation failure retires neither the child nor its presentation
capability. A source gap
marks incomplete coverage; bounded-backoff reattach preserves cursor, not a
second projection. Do not infer loss from branch-wide sequence on a
turn-filtered stream. Throwaway release handles have no reducer.

The hub carries an opaque observation capability and does not inspect its
concrete type. Faces use the same handle-owned read model with an atomic
snapshot and cursor. Keep existing bounded progress slots and choose
newcomers in stable id order. Turn, activity, tool count, timestamp and
provider usage are observations, not billing or authority. Material progress
can publish at the same durable revision within cadence; timestamps alone do
not publish. Counts become approximate after gaps until corrected by terminal
usage; terminal/removal clears progress. No face replays event prefixes.

**Agent transcript.** At most one nonroot agent of the attached tree per
face, any status; identity is agent id, not durable tree revision. An offline
view reads that child's own bound branch in one exact history load. For live
view register reduced tail before atomic canonical attachment; never replay
committed updates at/below its cursor. A terminal during read refreshes
baseline. Show a generation-fenced gap for unavailable earlier streaming or
later loss, once per coverage segment; resync retains it, canonical
settlement replaces it. Faces neither reduce events independently nor
reconstruct a lost stream. Child updates do not change root transcript, usage
or control.

Keep bounded keyed tool observations, evict settled before running. Each
start/result pair occupies one retained slot. A live running row overrides a
canonical interrupted placeholder, even when its observation precedes the
history cursor; a committed settled row supersedes the observation.
Completion settles that key immediately without awaiting terminal. A shared
row mapper preserves model-presented tool labels, canonical
activity/subjects, permitted reasoning, image metadata, composition and full
bounded delivered-mail details. Suppressed reasoning does not split prose.
Await subjects come from committed result observation, not clipped preview;
process subjects use the session's own context. Stored first-line mail
notices keep their text until the projection is rebuilt; their persisted row
format does not change.

Keys use canonical position, lane and fragment ordinal (chapter 01 section
12), never tail index or local event sequence. Keep whole canonical groups
and reserved offset slots across truncation and effect filtering; reserve the
truncation key separately. Retained composition lineage can age out. Emit
nested retained definitive effects in durable acceptance order after the
linked marker; verify exact child receipt and evaluation owner. Parent only
through that retained link, not row order/name/cell id. Missing/out-of-window
parent clears cell identity; no synthetic missing effect, timing or yield.
Provider-programmatic rows without owner do not use transient cell ids on
rebuild. Each call has one row. The cell result controls its own state, and
known nested failures contribute to its tally. Redact and bound canonical and
effect rows consistently; show truncation only for actually dropped older
material.

Scope snapshot/patch/stream to the agent; terminal and new-turn refresh patch
canonical rows instead of sending another full snapshot. Generation checks
and bumps share one lock at close, replace, new turn and session switch.
Close before ClearView/successor snapshot. Opening same live view is a no-op;
invalid scope or first read failure opens nothing with notice, and a failed
refresh retains last good rows. History reads are bounded, on a blocking
worker with a per-face permit. Bound mailbox's agent share independently of
root/terminal; merge same scope patches/appends, mark only that scope for
full resync on refusal. Detach drops all scope baselines, indexes and
observers even without a live hub. This view does not consume a progress
slot. Generic observation sender cannot publish keyed snapshot/patch
directly. Presentation never backpressures admission or terminal outcome.

**Mutation ownership.** All production mutation uses driver/hub FIFO, owned
blocking closures; reads do not queue. Ordinary guarded access uses the live
tree without cloning. Only a capacity-refused save detaches the candidate
it retains, parking it and pending effects asynchronously without holding
tree mutex or worker, retrying only fenced save until success or exact
owner/tree/host cancellation. One retained mutation per owner; no outage
deadline, no VCS/model/tool replay. Foreign revision, ambiguous backend or
corruption fails closed. Cancellation or shutdown while the store is still
full returns `recovery_storage_unavailable`, not preventive `storage_low`.
Colocated paid starts and parked wake leases wait on an authoritative save,
not an inferred success. The live capacity observation is process-local and
never replaces the tree revision CAS or a child lease. Guarded callbacks
that may publish work on detached state. Publish revision only on ack. A
dropped queued caller cannot abort a running closure. Abandonable undelivered
results undo their process-local claim exactly once, even through runtime
teardown where possible. Owed claim
releases and effect completion do not give up their writer position. Log
undeliverable release work, not a fabricated rollback.

All VCS probes/effects await outside tree writers and lock. Revalidate probe
facts against rows. A required answer that the port cannot supply refuses the
operation, not an absent result. If the rows have moved, refuse with
`target_changed`. Mint can reclaim owned Git orphan (section 6.1); native
discovery avoids occupied unrecorded directories. Publish reservations before
dispatch. A dropped caller hands tickets to a release owner; dispatched
serial batch (including mint and rescue) stays owned independently until the
executor exits. At process exit a between-call drop leaves recovery, not
cancellation proof for blocking work. Empty drain does not publish.
Unacknowledged initial dispatch requeues only unrun reservations; partial
stage publication leaves its durable records, not a blind requeue. Publish
acknowledged results before dependent work. A caller holding effects across
other awaits hands them to a release owner on early return or abort. One
release owner runs dormant reclamation's job stop and gated dispatch; a
refused job stop abandons that dispatch to recovery.

**Runner effects.** Publish one exact stage per runner VCS effect before
dispatch; its bounded kind-specific codec binds node, inputs, class and
expected ref/commit only for verifiable stages. A runner step rejoins by
exact key or uses its stored answer, not alongside an owned step. An
ambiguous stage never supplies authority to retry on reopen. Settle stage in
the effect-answer revision. Reproducible stages (including mint, seal,
reclaim, removal, base pins and refresh) retain identity/failure while open
and may rerun only at the effect's next authorized dispatch; no automatic
replay by open alone. Adopts and hooks are ambiguous and fault on lost
outcome. Verifiable stages check expected result before rerun; single-runner
VCS has no verifiable stage. Explicit unstaged scopes (e.g. attachment pin
refresh, unpin, rescue) use their own keys and rederive on attach/settle. An
undeclared scope is a defect. In-process VCS records no runner stage.

Cross-runner copy is Git only. Snapshot exact parent live content with secret
exclusions on its runner, pin it, create a bundle excluding verified
target-held ancestors, relay bounded chunks by SHA-256 without storing bundle
bytes on the host, and verify/apply into a tree-and-runner-scoped target
mirror before mint. Record successful bundle tips boundedly. Later operations
use saved port/mirror and cannot steal overlapping routes. Live-fork catch-up
is disabled for cross-runner copies. Their ahead/behind counts are unknown.
Seal locally then carry exact pinned candidate/base back through a verifiable
apply: matching ref means done, different refuses/faults without overwriting,
absent permits transfer. Uncertain response uses same verification. Remove
upload on any outcome and sweep stale transfers. Adoption and conflict
pinning run on target runner; never use a remote path locally. Mint/transfer
stage retries converge by exact identity. Do not run an older nonrouting
build until cross-runner trees are closed or retired; deploy recovery is
forward-only (chapter 02 section 4.6).

**Child ownership.** One actor per attached child drives its waiter beside
serialized commands and is the sole pending-decision decider. It ends when
waiter and session are gone. Opening, resident and releasing own one exact
slot; only resident takes new work. Dormant has no slot; tree dormancy also
needs no resident root. Check slots and shutdown under the same admission
lock. On opening, cancel/close wins first, mail follows admitted turn or
retries busy slot, and wake only from a park. Triggers stay in tree mail/wake
or owned tasks, not an extra queue.

Followup owns exact live session admission and result registration
independently of requester. Serialize per child without holding live map
across I/O. Terminal handoff, restart and release drain delivery then recheck
exact turn/admissibility; list, steer and close can still admit. Cancelling
an abandoned actor request does not discard an already owned delivery. Close
keeps its retiring slot until release returns. A startup caller can cancel
only its reservation or transferred turn.

Tracked retirement joins exact cancellation, release and locator publication
independent of callers. Concurrent joins share outcome; pending is not
not-live. A joiner deadline never clears ownership or completes the receipt.
Only the release owner publishes its deadline evidence. Joiner deadline
expiry is a typed refusal, distinct from the owner-confirmed failures
reported through bounded cancel and batch cancel. The explicit joiner's
bound is cancel settle plus session release (five plus sixty seconds). Owner
records slow release and later actual result; late success still publishes.
Release bound covers in-flight store operation and shutdown commit. Contained
panic or returned cleanup/ publication failure clears exact slot only after
recording scoped recovery evidence. Startup owner drop does likewise unless
it already transferred/published; outside the executor log and let teardown
own abandonment. A stale completion does not fault a replacement. Faulted or
still-unresolved releases (including read failure) trigger recovery after
slot removal; clean releases do not.

Classify authoritative terminal, not delivery of its handle. A committed
failure can seal partial work; missing terminal or recovery-required does not
correct or seal. Retained terminal is read at its publication checkpoint
(authenticated fallback if pruned), never claimed corrupt merely due to later
history. Submission is not proof of release. Preserve original plus
retirement failure. Reports bind tree, attempt and exact turn (or unadmitted
startup), never match ids alone; a caller cannot republish onto newer
ownership or another operation's targets. Owner fault still fences a newer
unstarted followup held by that slot, so refusal cannot roll back the
evidence. Late joiners do not re-fence, re-push or re-seal. Cleanup timings
are telemetry only.

Requested close/interrupt retains real turn ownership through terminal or
release. Close of a sealing copy preserves exact seal ownership, with close
on the attempt; later seal only closes node if session settled (section
14.2). Attempt-end/close retires matching live turns, then stops exact job
owners (including jobs promoted during cancellation) before effects, attempts
every owner and records scoped faults. Do not scan historical attempts or
abandon effects on job-stop failure. Retire own ending session before
reporting cleanup failure. Seal ownership survives draining and is not
reconstructed as a runnable ticket by fault.

**Shutdown.** Close admission and join tracked recovery under one bounded
allowance, abort/join remainder before releasing leases. Cancel openings and
retire deepest-first, siblings concurrently, within one two-second join
budget. Wait for level release, waiter fold and cancelled startups before
joining ancestors. A shallower turn keeps running until its level starts,
within the same allowance, while admission and live mail remain closed. When
the budget expires, signal remaining levels and report cut-short releases
(handoff rule in section 14.1). Join retirement tasks that own
job/effect/receipt settlement even after slots clear, including headless exit
with no live child. If a headless exit exhausts that allowance, it reports a
bounded failure without dropping existing release owners or fault evidence.
Bound the final released waiters' folds separately; a cursor-only release
page need not save. Never abort ordinary release owners; they belong to tree
not root. Abort remaining observation and recovery tasks after the bounded
join. Return typed child failures but still attempt canonical parent release
and keep its successful locator. Batch reports retain target order despite
concurrent completion.

Process-exit abandonment is distinct: stop admission, abort/join recovery,
cancel startups and abort retirements; batch-release root and live/retiring
child leases under the one-second exit bound, without waiting for provider
settle or tree publish. This is not joined retirement.

Tool cancellation receipts remain prepared until owned release and
publication settle; caller receives intent ack as in section 4.5. Owner emits
one scoped detach/fault notice, not one per joiner; navigator detaches of
live/opening/retiring wait for outcome. A bound child without live owner can
detach at cancellation admission. Register observer before first snapshot and
report overflow count only; typed background logging does not expose content.
Refused retirement records failed receipt; prepared replay refuses another
dispatch, completed replay never touches a later turn. Dropped requester
leaves owner to finish; crash leaves prepared receipt and intent for exact
recovery, not replay.

## 17. Known limits

Cards omit depth remaining and timing (section 1.1). A detached
snapshot minted over a candidate can fail a Git status probe without changing
seal/adopt behavior. A schema fingerprint is an admission check, not recovery
authority (section 14). Fork checkouts use independent build state;
cache/locking tradeoffs are in section 6.6, not an isolation guarantee.
