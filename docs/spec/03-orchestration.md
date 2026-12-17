# Orchestration

`plakd-core` owns hosted orchestration and the tree store; the workspace
operations it drives live in `plakd-runner`. Tree and product session records share the product store (section 14).
The product layer in `plakd-core` supplies product policy, configuration and
wire presentation. The hosted root and children use the shared runtime
through the `plakous` facade: its `agent` and `sessions` modules supply the
agent, turn and session ports, and `runtime` supplies task scheduling.
Plakous owns no topology. Spawn is a clean create with a distinct driver,
canonical history, checkpoint, locator, provider binding and terminal
authority; it never copies a conversation.

## 1. Templates and the working set

A template is one named entry in the `templates` object of the hosted
settings document. Its name starts with a lowercase ASCII letter and
continues with lowercase letters, digits or hyphens, within the length bound
and reserved names that `plakd-wire-types` owns. See
[chapter 07](07-config-reference.md#4-templates) for template fields
and reference checks. Unknown keys refuse; they do not grant capabilities.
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
learn. [Built-in roster defaults](07-config-reference.md#7-shipped-presets)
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
enter the digest. The hosted freeze records no tool or MCP option tables; a
line reads them from the settings revision its tree pinned. Spawn, card rendering and binding all take authority from that
same digested roster. Every effective orchestration bound, including the
fixed cell budget, is part of epoch authority. Only the home's settings
document sets orchestration bounds (chapter 07).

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

The caller's epoch owns spawn authority and cell budget. A child inherits the caller's epoch at spawn and keeps its own card,
tool tables, tier, turn and transient-resume bounds and mint hook for bind,
reopen and followup. Its card sets composition; omission pins FollowCatalog,
not the parent's composition. The saved parent composition matters only for
an untemplated bind. The root follows the current epoch for its bind, profile
and per-prompt attempt bound; housekeeping uses that epoch (with the section
6.7 age override). Open verifies all retained digests and refuses missing
epoch references. A spawn on a frozen card that names a runner refuses
`mint_unavailable`; the spawn's `machine` places a child (section 2).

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
mid-reservation, an invalid digest or more referenced epochs than
`MAX_REFERENCED_EPOCHS` in `plakd-core` allows. A child spawn does not block
it. Finished and closed rows still pin their epoch until removed; the bound's
remedy is a new session, not closing them. A quiescent roster apply replaces
a root-only current epoch; otherwise append. Switch preserves live
descendants and commits the workflow with exact pending epoch bytes before
runtime publication. The new root compiles against a detached copy with that
epoch appended. Its feed fact publishes the product successor, root head and
append and removes the pending record in one custody-fenced transaction
(section 14.3). A tuple-only Switch moves the root binding as a line-head
view, even with live descendants. A quiescent model rebind that appends on
the same tree keeps its working set, cards, bounds, tool tables, account
roster and root template, and changes only the root's account, model and
effort. It never rereads the home roster.

Profile Fork opens a separate tree seeded by the requested profile,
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
unchanged. Product binding uses the same membership checks; per-model admission stays at the product boundary. The tree checks
frozen membership only: it classifies by kind and keeps the full named
reference. It never parses provider names, admits unenrolled siblings or
falls back. A root-only account change moves only the line binding, not
the card roster or epoch; the root receives its own exact runtime admission.
A child controller provides only its declared bind, mail,
cancellation and recovery services; an undeclared service grants none.

## 2. Tiers and workspaces

Spawn requires a template and a nonempty prompt; omissions are diagnosed
before execution. Tier is `read_only` or `mutate`, defaulting to the template
ceiling; clip a higher request to the ceiling rather than refuse, and report
the effective tier. `execute` reads as `read_only`. `read_only`
omits workspace writers in Direct and nested menus and fence hidden
invocations. Instructions follow the filtered catalog, which still passes the
exact provider's admission check. Plans keep their canonical mutating
capability, and read-only Code Mode markers and granted topology names
remain. A tier is not a sandbox: both tiers allow processes with host
authority. A parent tier never limits child tier or adoption. A read-only
node with the adoption grant can land a child's candidate even though it
cannot patch the checkout with file tools.

Inherit (default) shares live cwd; fork mints a mutable worktree or, below
mutate, a detached snapshot. One sealed input requires a copy (section 4.1).
Share only file-disjoint writers or sequence them. Copy fences follow the
actual checkout, including inherited copies, regardless of tier.

`machine` names a paired runner; omitted, `local` or the caller's own runner
name means the caller's runner. A child on another machine needs
`workspace_path`, an absolute directory on that machine, and refuses
`runner_mismatch` without one; a name outside the host's paired set refuses
`runner_not_configured` before reservation. Copies are minted only on the
session's runner, so `workspace=fork` with a machine or a path, or from a
caller off the session's runner, refuses `cross_runner_copy_unavailable`. A
child given a directory works in it directly. The node records its machine
and directory; its line is created on that machine, and its Start, its
`list_agents` row and the topology view name both. Inherit cannot cross
runners. Stamp, base and occupancy identify runner plus path.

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

Creation, Start acknowledgement and live registration share one startup
deadline, starting before reservation. Reserve part of it for startup after
catalog resolution. The startup reservation fences sealing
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
carries it only with a nonempty menu and depth remaining. `spawn_agent`,
`wait_agents` and `stop_agent` require it and remaining depth; spawn also
needs a menu. `list_agents` and `message_agent` require it or peers;
`apply_agent_changes` requires it, and adopting also needs `may_adopt` (root
or an eligible template). `submit_result` compiles only on a child whose
current attempt has an `output_schema`, with that schema as its arguments.
Recovery has no model slot; see sections 4.5a and 14. The topology paragraph
requires compiled spawn. Start states the child's actual composition, tier,
workspace (shared checkout, own fork, or machine and directory) and how its
result settles. Every route presents the same Plak topology names; process
await and stop stay the pack's own tools.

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
code; old schema inputs are not upgraded in place. Suggest operator
recovery or explicit rebind without changing the held turn or operation
guards.

### 3.1 The spawn graph is the capability grant

The roster writer controls all directly or transitively reachable template
capabilities. There is no parent-subset check on optional tools. Validate
each tool reference at load (including MCP server/tool allowlists) and its
exact route at bind; the edit ceiling still uses clipping, not refusal.

## 4. The topology tools

The topology registry owns tool IDs, closed schemas, serial/nested admission
and effect classifications. List and await are read-only; other topology
effects mutate. Requests deny unknown fields separately from other schema
errors. Failures carry a code, bounded message and optional typed advice
(section 2.1). Replay matches tool name and full canonical request digest,
including refusals; a different request at the same call id needs recovery.

### 4.1 `spawn_agent`

Probe product capacity before bind, mint or tree writes (chapter 02 section
2.2). Storage refusal spends no child or attempt, does not stop existing work,
and gives a path-free operator remedy, never advice to delete files or retry.
Enumerate only permitted templates. Unknown in the epoch and known but
off-menu are distinct refusals; neither invokes the binder. An
`output_schema` must be a portable object without references, combinators or open additional
properties. Bounds and exact request/receipt fields belong to the topology
registry. Without `output_schema` the child settles on its final text
(section 5.2). A description labels the attempt but does not bind it. The receipt
names the admitted attempt, effective tier, saved runner and workspace mode
(plus base for a copy); it is not a result.

Exactly one sealed input is allowed, and requires fork. Mint over its pinned
commit/snapshot rather than live state; spawn never merges. An attempt id
without a seal is `input_not_sealed`.

### 4.2 `list_agents`

One call returns one bounded page: active agents in tree order, then finished
ones newest first, after `offset` and up to `limit` rows. Closed agents are
left out unless `include_closed`. A page stops before the protocol's byte
cap and reports `total` and, when more remain, `next_offset`. Rows name
status, template, bounded description, tier, machine, workspace path,
attempt, fork and unadopted candidate.

Divergence counts exclude empty work and mint-time dirt: a fresh dirty-parent
fork is zero ahead and behind, a later live edit counts once, and committing
only the base tree adds nothing. Rows without a base have no divergence
counts. Git counts differing commits and at most one dirty increment after
comparing tracked/untracked nonsecret changes against HEAD and exact raw base
bytes; no filters, rename detection, object writes or optional locks. JJ
counts nonempty commits in its base ranges, excluding copied base content on
the parent side. Reads are bounded; observations cached for one probe never
survive a later render.

Candidate rows expose immutable commit and base. List names a machine by
its current pairing, else by its saved runner id.

List does not acknowledge mail. Unread inbox previews are bounded in count
and size separately from full delivery; Result headers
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

### 4.3 `message_agent`

Send bounded nonempty mail to a peer, never self. The host picks the
delivery: a direct parent's message steers its running child within the
current turn and re-tasks its idle completed, failed or interrupted child on
a new attempt (section 5.3); any other message waits in the recipient's
inbox. Default purpose is coordinate; only reply requires a valid reply link
and others refuse it. Only the host authors Result. Refresh applies only to a
re-task: it is opt-out for eligible Git live forks, and explicit true on an
ineligible copy refuses (section 6.8).

A receipt identifies the mail and started, queued or steered disposition,
plus any bounded refresh notice. Reports on refreshed/skipped/conflicted
copies ride the child's Start and count against queued bytes, not the sender
body. Replay preserves the notices without redoing the refresh. A successful
new Start is distinct from rejoining a live turn: if another command wins
Start, deliver instead as follow-up once live and record queued only on
admission. A missing admission is not success. Serialize competing mail
Starts; a busy slot is not a child fault. Section 9 governs interrupted-turn
redelivery and the one send deadline. Only the send that opened the attempt
can withdraw it, and only while no fact has settled its command (section
14.3); uncertainty retains it.

Bound unread records per recipient and queued bytes per tree. Prune old
acknowledged headers, keeping the current-attempt Result witness for each
eligible nonclosed child even when outside the read preview window. IDs
increase across pruning and numeric reconstruction; malformed saved IDs
refuse. Replay treats pruned mail as consumed. Pruning never republishes a
Result. Fit the escaped envelope without dropping it for output size alone;
full output remains on the attempt. See section 5.3 for re-task refusals.

### 4.4 `wait_agents`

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

**Output budget.** `WAIT_OUTPUT_BYTES` in `plakd-core` bounds the
serialized result. Always return row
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

### 4.5 `stop_agent`

`mode=interrupt` (the default) cancels the child's current turn;
`mode=close` closes the child and its subtree. A close with
`discard_workspace` also discards the closed child's fork as section 4.7
does and answers with the discard's receipt once it settles. The initial
response acknowledges durable intent and observes dispatch only if the exact
owner actually received cancellation, not merely if release was polled. Wait
at most the cancel-settle bound for that signal; expiry or dropped sender
still acknowledges intent, never release. A later retirement fault goes to
recovery/notice regardless of response timing. A join timeout does not
settle the prepared operation or authorize a second fault. The host
acknowledges a close even when there is no live canceller. Navigator close,
interrupt and stop-all behave the same; completion and receipt settle
asynchronously and pending replay cannot redispatch. See section 9 for
attempt and descendant effects.

Close stops promoted jobs before sealing. Failed turns, including
recovery-required, stop their own promoted jobs with attempt-end attribution
unless committed same-key release leaves them to a successor. A cleanup
failure stays unresolved. Interrupt preserves promoted jobs and their
same-branch services; parked child jobs stay visible/count as live jobs.

For a legacy runner job-read refusal recorded during child creation without a
bound child or turn, recovery and a close check the deterministic
accepted-create identity before settling it. Proven absence or an authenticated
never-started genesis allows a `spawn_refused` settlement without retrying
creation. Retirement of a retained genesis is durably fenced before
archive and delete; a retry finishes the same retirement before settling the
attempt. Missing or inconclusive evidence does not authorize retirement.
Cleanup waits for a child-minted copy's placement and never removes a
workspace the child only inherited.

### 4.5a The operator's retry of one child's recovery

Recovery has no model tool. The operator topology request `recover_agent`
uses the operator port regardless of caller, for an exact non-root child of a live, interrupted or
terminal-cleanup tree. An optional stale attempt refuses; an ineligible
settled node reports current state without a receipt or another recovery. If
session settlement leaves interrupted VCS work, report the blocker; close
after inspection. The confirmed Agents action also fences tree, revision,
child and attempt, allows failed-idle or recovery-required, and is not root
Recover. It runs tracked by the hub without holding the tree mutex during
lease wait; shutdown joins then aborts within its shutdown bound before
release.

Only the explicit retry port waits for a lapsed lease: poll within a bounded
window and release the child between tries. A live owner/startup/release is not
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

Only a child whose current attempt has an `output_schema` is offered
`submit_result`. Its arguments are the result object itself, with no token;
the host binds it to the caller's current attempt. The root, a freeform
attempt and an attempt that already submitted refuse it; a schema mismatch
names the failing rule. The submission is recorded on the attempt, so it
survives a reload, and the receipt identifies the attempt, not a candidate
before seal. See section 5.2 for settlement.

### 4.7 `apply_agent_changes`

`action=adopt` lands the named forked child's latest unadopted candidate. See
section 7 for authority and conflicts. Running jobs do not prevent landing; a
stored warning identifies processes still using the target. Return exact
before/after identity and total change count; the bounded path display keeps
rename pairs on both backends and is lossy only in presentation, not path
bytes.

`action=discard` relinquishes the child's copy and its exact unadopted
candidates, which are fenced before removal and never adoptable afterward.
Refuse live/unresolved occupants or a dependent live copy base. Save
`discarding` and prepared operation before removing; only acknowledged
removal publishes `discarded` and a successful receipt. Failure retains
reservation, files and pins for recovery; pending replay cannot remove again.
Reopen faults nonclosed occupants, not the owner of the removed copy.
Unresolved session/seal work is not discardable. A child that shared its
parent's checkout has nothing to apply.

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

### 4.8 Error codes

`TopologyErrorCode` in `plakd-wire-types` owns the closed wire vocabulary.
Unknown spellings do not deserialize.

## 5. Attempts

The attempt owns submission, turn, failure, block reason, usage and
candidate, not the reusable node. Output is derived from its submitted
intent. Running/submitted are nonterminal attempts. Completed and failed
nodes are idle; closed and unresolved recovery-required nodes cannot run
normally. Finished-node accounting also includes those last two; an await
also settles on interrupted, never sealing. A failure specifically recorded
as abandoned turn refunds the attempt budget, not a generic failure.

### 5.1 `request_key` and spawn identity

A keyed spawn deduplicates independent calls using immutable admitted caller,
template, description, prompt, schema digest and workspace mode. An
explicit machine and workspace path are part of the keyed brief when
supplied; tier is not. Exact repeat returns the original receipt regardless
of current node or head; changed brief or another caller conflicts without revealing its
child. A missing identity needs recovery, not reconstruction. The call-id
request digest separately deduplicates retries of one call. Retasked attempts
retain their predecessor. Store admission is in section 14.

### 5.2 `submit_result` and `completed_without_submission`

A live placement hold keeps exact driver, turn and attempt, spends no
turn and admits no correction. Same-runner reconciliation preserves the
binding and current release lease. Held wakes stay unread and unclaimed,
except mail committed to the held turn. Check the child's placement before
reservation and binding; a prebind closure withdraws the unadmitted wake, and
availability uses a fresh command id for the batch. An outage supplies
neither a timer nor consent. Corrective Starts wait outside tree/live locks,
and Stop wins before admission. Section 14.1 governs loss of the owner, not
the link.

An attempt with an `output_schema` takes its output only from a schema-valid
`submit_result`, never its last assistant text. A freeform attempt settles
completed when a turn completes with nonempty final assistant text, its
output that text, bounded and stored as a JSON string; an empty final text
settles `completed_without_submission`. It gets no correction rounds. Persist
anchored submission idempotently; deleting its view and
refolding recovers the same bytes. Submission alone seals or pushes nothing.
Attempt end closes descendants without mail and stops jobs before seal; a
child that settles with descendants still unfinished closes them rather than
refusing its result; an
interrupt preserves the attempt, its children and its promoted jobs.
Unresolved recovery does not itself end the attempt (see section 4.5 for
failed-turn cleanup).

On unsubmitted turn completion with live or newly arrived work, park. Live
work means own promoted jobs or children still owing reports, including
sealing, not interrupted or recovery-required. Release the bound turn and
settle await receipts but keep the session attached and the attempt
running without a nudge. Already-admitted queued follow-up binds instead,
even past the ceiling; its unsubmitted end blocks. A delivery racing the
terminal remains unread for a wake, unless the attempt submitted or is
ending, which refuses the send and settles it read. Wait for any in-flight
delivery before wake; busy startup/retirement alone does not mean terminal.
Interrupt racing the park decision wins; cells are cleaned up, never wake
sources.

The shared coalescer uses the role's triggers and guards: fixed child
coalescing after arrival (with a separate safety tick), and a quiet window
reset on changed root arrivals (section 8). A child wakes on own
job terminal, mail of either priority, or loss of last live work without a
report. Previously carried pending work is not a fresh trigger. A HostWake is
one new turn on the same attempt, spending a turn, with no park timer.
The ceiling blocks unsubmitted attempts instead of parking or correcting.
Cancel before admission leaves batch unread; after it cancel the exact turn.
Definite rejection releases the batch; a failed wake ends the attempt,
refuses waiting mail and records its ids. A possibly admitted wake whose
batch cannot settle is cancelled and held for feed recovery. Park itself
never settles the parent's wait.

With neither work nor submission, a schema attempt gets at most one reminder
and one force Start, with durable per-attempt round identity and within turn
budget. Force is a prompt instruction, not request-level required tool
choice. A failed Start needs recovery, not a missed submission. A submitted
attempt gets no correction. Exhausting the harness ends
`completed_without_submission` and still seals a copy.

### 5.3 Re-tasking a finished child

Only the direct parent with grant can open a fresh attempt on an idle
completed, failed or interrupted node, by messaging it; the attempt keeps the
node's result schema.
An interrupted predecessor becomes cancelled without result; prior output,
usage and candidates remain. Reuse the copy without adopting; a failed
partial candidate remains separately adoptable. Refresh eligible forks before
opening (section 6.8).

A recovery-held child is not re-tasked until the operator settles its
recovery (section 4.5a). Revalidate ownership,
workspace, schema and budgets before new admission. A held owner-loss or
handoff attempt may be superseded only without owner, owed recovery or
pending continuation; its old turn is never a resume Start. A spent ceiling
is not renewed except by a freshly admitted attempt.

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

Retirement, when the home enables it, records new retirement intents;
existing intents remain obligations after restart or disabling. Age starts at
attempt end, not delivery or read; a home-wide age override, when set,
applies to all trees. Current epoch count acts independently, oldest first.
Close requests immediate retirement under the same proof. Collect leaves
first. Live, undelivered, waited-on, unresolved, unsealed or unfacted-command
occupants are not eligible. Require terminal mail disposition or a result
witness no longer subject to return/rollback; absence proves nothing.

When the home requires an archive receipt, require local immutable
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

Merge whole parent P and child C over logical base B, not HEAD; no parent tree
change means no refresh. A conflict wholly of text (contents or add/add)
merges with markers, parent side first, when the host asks; record its paths
on the copy, name them in the Start line with the sides and ask the child to
resolve them. Adopt refuses a candidate still holding an opening or closing
marker line in a recorded path; a landing clears them. Any other conflict, or
a host that does not ask, leaves exact old files, branch, index and base,
giving paths to parent and child. Clean prep writes a deterministic checkpoint
Mc with P's tree and parents old HEAD and P. Reserve mailbox capacity
including the bounded Start line. Publish a plan binding request digest,
snapshots, result, branch and old/new heads before copy writes. Apply an
atomic worktree-only patch, CAS branch, reset only index to Mc, CAS base pin
to P; then advance row/generation and admit. Child deltas stay uncommitted.
Pending ownership blocks other followup, adopt, discard, reclamation and
retirement.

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
adoption opens under recovery hold, not retry. Keep adopter and exact
before/after provenance after copy removal until candidate collection; no
merged-at commit on refusal. The adopt receipt names the target's before and
after identity. A process warning is part of the stored receipt.

A conflict changes neither checkout and refuses `merge_conflict` with its
paths; the adopter re-tasks the child to redo its work on its current state.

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

A conflict is only a refusal, leaving files, index and HEAD untouched.

### 7.3 The JJ recipe

Merge exact immutable base, candidate and current target trees with JJ
itself: rebase a scratch commit carrying the candidate tree over the base
onto the snapshotted target working-copy commit. Do not rebase/squash child
history or include post-seal edits. Check expected identity against the
target snapshot. A new conflict leaves the target's files and working-copy
commit unchanged and reports contents paths. Refuse a landing that
would overwrite an untracked target entry. Squash a clean result into only
the target's working-copy commit, which JJ checks out. Child files and trees
are preserved. Count exact changed paths. Abandon scratch commits afterwards.
Uncertain squash or provenance publication needs recovery, not global
rollback. A started step finishes or reaches its deadline even if the caller
stops waiting.

### 7.4 Authority and refusals

The root or a node with `may_adopt` can land only sealed candidates from its
subtree, not its own work. Refuse already accepted work. Refuse JJ landing
into a copy on which an unfinished copy depends; Git does not rewrite that
descendant. Refuse an input delta not already covered by this target,
including a base accepted elsewhere without an adopted carrier. Read saved
mint input identity, independent of live ancestry and later base changes. Own
acceptance or inherit acceptance in the same checkout covers it. Otherwise
follow transitive carriers proven by ordered seal/adopt facts, including later
seals from input copy or adopter; not wall time or repository guesses. Name
the missing input/adopter; when an inherit adopter is in another checkout, ask
it to land there, not seal. A relinquished input or same workspace is not a
blocker; clean removal does not relinquish one.

## 8. Wait and pushed completion

Push at most one host-authored Result per terminal attempt, after seal for
copies and after turn end for inherit. An interrupt or close sends no result.
Include attempt/status, sealed candidate and bounded first-line excerpt, not
full output. Capacity overflow drops the push and faults the child by
attempt; wait still has its result (section 4.4).

An idle root wakes only on unread Result or Question mail, and its line
wakes only on new process terminals. While any root command is unresolved
no other wake is staged, so a burst coalesces into the wake already on its
way. A user prompt always wins; a busy root, an unresolved root command, a
closed or recovery-required root, wake suppression or a pause prevents
waking. Other mail rides next admission. Process-only wake works without a
tree; command identity includes all triggering process numbers, not notice
text. Use a host-authored Instruction to continue, not a user transcript
row; a content-free system note identifies triggers. Driver inserts/consumes
notices at admission. Waking roots and parked children may end turns with
live descendants. Round capacity resets on a new turn only; no wake merely
because the prior turn exhausted rounds.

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
preflight retains mail and pauses until prompt. The tree stages a wake in its
outbox in the transaction that records it, and an undelivered wake is
redelivered without consuming mail or pausing (chapter 02 section 4.8).
Never log session content. Integrity, ownership and compatibility refusals
pause.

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
are interrupting. The cascade reaches each child line as a control in the
tree's outbox; the requesting path does not wait for release. Release
failure is a retirement fault. An interrupted child keeps its attempt
without a seal, result or failure. Release advances its locator.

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
pre-submission cancelled/expired followup opening is withdrawn only while no
fact has settled its command (section 14.3); a failed withdrawal preserves the started attempt or holds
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

Each line's session store is its own (chapter 02 section 2.2), so a child's
storage pressure does not draw on the root's store.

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
attempt/assignment, canonical failure, running jobs and unread mailbox.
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

The root and its descendants share the credential gateway's per-account
relay bound for each gateway account they use (chapter 02 section 4.7).
Compaction counts. A gateway `busy` refusal parks the unsent request and
retries it; the request publishes one queued observation, parked time does
not spend the operation deadline, and the request keeps its running
attempt, not another failed terminal or Resume.

## 11. Code Mode cells and the per-cell budget

JS and Python cells expose only granted nested topology names. One
host dispatch gate counts spawn and fresh-attempt followup, not waits,
ordinary mail, submit, management or adoption. Identity includes caller,
evaluation operation, interpreter generation and cell, not nested sequence,
call id or depth. Charge before request dedup and tree capacity. Exhaustion
(refused also on poisoned budget lock) is an ordinary tool error with cell id
and count, allowing management of already started work. Freeze the fixed
ceiling with the epoch; an absent field reads as the ceiling without
rewriting. Bound retained counters, evicting the oldest cell first. L0
never counts topology calls. A cell replay journal can describe nested
return values, but topology identity still deduplicates effects.

## 12. The copy shim

The hosted workspace supplies its required process prefix explicitly;
Plakous validates its canonical path and opened identity at spawn. A known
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
forms. The exact command/option inventory lives in the shim scripts under
`crates/hosting/plakd-runner/src/workspace/git_redirect_fence/`.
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
process authority remains (chapter 04 sections 2.2 and 2.4).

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
host ecosystem policy, can prepare caches. A hosted tree runs no hook:
hosted templates carry no `on_mint`, and a child whose template sets
`requires_native_mint` is refused (section 14.4).

## 14. Persistence, reopen, and recovery

Tree and product session intents, feed-derived views, and external-effect
records live in the Tree object's storage (chapter 02 section 2.2); runtime
authority remains in each line's session store. The product's account
choices and root continuation inputs belong to chapter 02 sections 2.6 and
4.4.1. Retirement summaries and archive receipts survive runtime deletion
but do not grant checkpoint or move authority; tree deletion removes them.

Tree and product rows commit in one object transaction, never held through
runtime or workspace I/O. Compound batch and switch saves use the same
transaction for both domains (sections 8 and 14.3). Schema admission and
revisions follow chapter 02 section 2.2. Generation cuts follow chapter
00's persisted-version rule and chapter 02 section 2.5. Writes enforce
foreign keys.

Save proves custody, CASes the tree revision and writes only its changed rows
in one transaction. Only an absent tree requires an initial insert.
No unrelated tree changes that revision. A baseline is reusable only for the
exact stored revision and custody grant; loads refresh it and
missing/stale/refused/ambiguous images rebuild from current rows. A refused
transaction drops it. A save that changes no revision writes no tree rows;
crash outcome is old or new. Refusals identify static phase and SQLite
category without backend text; failed commit is ambiguous until durable
reconciliation, not license to guess a locator. Imports, GC, recovery and
view repair all use fenced save/delete, not raw codecs. Schema admission
does not edit tree rows. A deleted tree refuses later saves; ids are never
reused. Each row has at most one in-flight status. A node seals and a
workspace adopts; neither status appears on the other kind of row.

**Custody.** Custody is the Tree object's admission generation (chapter 02
section 2.2), distinct from the stable home identity used for runner
pairing. Each activation takes custody of its one tree when it admits, and
every transaction rechecks that generation: a write under an earlier
activation's claim, or for another tree, refuses as not in custody and
writes nothing. A new activation runs the same recovery law.

A read-only child transcript can fall back to an unsaved fold on a busy or
full projection write. The fallback does not advance the saved cursor.
A child conversation whose node has no active turn and is not sealing, or
whose node is gone, saves no open turn: such a fold is served unsaved, and
each tree save deletes its views that still hold one.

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
interrupted attempt without owner-loss cause. A subsequent re-task waits for
operator recovery (section 4.5a); ordinary mail does not start it.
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
outcome; binding clears only its matching materialization failure. Exact
terminal evidence wins over a park or reminder (section 5.2), not an already
settled outcome.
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

Reopen does not retry ambiguous seals/adopts/removals. Once session debt
settles, remaining workspace ambiguity still holds the node, surfaced as
workspace recovery; inspect before closing. Any failed retry of an
interrupted adoption keeps the `adopting` row and recovery hold. The
operator inspects the target before closing; the copy and its provenance
pins remain until tree deletion. A failed seal itself reports
unavailable with inspect/close, not interrupted VCS or success. A closed
copy's removal may retry through section 4.7.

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
and payload inventories (`plakd-core`, `orchestration/store/schema.rs`).
In particular:
- Genesis/epochs, spawn identity, grants, attempts, mail and prepared
  commands are intents. A command intent never changes; what became of it
  (accepted, rejected, its turn) is a view of the recipient's feed, and
  withdrawal is the tree's own decision for a command that has no fact.
- Workspaces, candidates and VCS stages are external-effect records
  (section 14.4). Their outcomes are recorded from the runner's answer,
  never inferred from current workspace status.
- Strict keyed codecs check identity/digest and reject unknown input;
  encoding changes follow the persisted-version rule (chapter 00), not
  permissive parsing.

A line reports each page of its committed feed to the tree with the
bounded reads its records name. The tree applies only records past the
conversation's projector cursor; they must belong to the line's session
and branch and be contiguous, and a seeded line's first record must be its
genesis. A page that breaks its bounds or these rules applies none of its
records and settles the node `recovery_required`. The session projector
(chapter 02 section 2.6) derives the views; the tree then joins the page's
facts in order: an accepted command acknowledges its mail and binds its
turn, which moves a `pending` child to `running`; a committed tool result
settles its topology receipt; a turn terminal settles the attempt (section
5.2), and a child that settled with unfinished descendants closes them.
Each checkpoint advances the node's head. Views, cursor, tree rows and wait
settlements (section 8) commit in one transaction.

### 14.4 Hosted placement (preview)

On the hosted host (chapter 02 §4.8) one tree object owns the tree store
and the product rows of that tree in one storage; a save that changes
both commits in one transaction. Custody is the tree object's durable
generation: one object instance is the only holder, and a new instance
fences the previous one by advancing the generation. Every write
transaction verifies the current generation.

Hosted SQLite stores large tree values in bounded chunks. The row and its
chunks publish or roll back together in the same generation-fenced
transaction. On reopen the codec verifies and reconstructs the exact
value. An unrepresentable write is non-retryable; a storage-full refusal
answers `recovery_storage_unavailable` and can be retried once capacity is
available.

Each node's line runs in its own line object, which owns that line's
runtime store, turns and terminal results; a child placed on another
paired machine has its line created on that machine's runner. The tree
object never drives a model loop or writes runtime history; it projects
committed line facts.
Spawn, mail, wait, interrupt, close, submit and adoption keep sections 4
to 9. A topology tool call of a line is an object-protocol request keyed
by line, call and attempt and answered with the receipt of the tree
transition; a retried call returns that receipt. Tree-to-line commands
to a child carry the line's expected head and attempt as receiver
expectations. A root prompt carries no head: the root's line admits it
against its own turn and queue, and the tree's projected head trails the
line's own commits, such as a compaction's successor. A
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

Workspace effects (mint, seal, adopt, refresh, unmint, unpin, reclaim) are
runner tree operations keyed by tree and recorded operation id and issued
by the tree object's host instance (chapter 01 §8.4). Reopen and recovery
follow sections 14.1 and 14.2 on every object wake, rebuilt from storage;
an outstanding message, runner operation or line terminal is reconciled by
its stable identity, never by repeating the effect.

A hosted tree runs its workspace effects on the session's paired runner,
the one its root runs on. `workspace=fork` mints the child's copy there;
a template that pins `runner` or sets `requires_native_mint` refuses
`mint_unavailable`; `spawn_agent`'s `machine` places a child on another
runner (section 2).

Each effect is one stage: an `agent_operations` row of kind `vcs_stage`
whose request is the exact `vcs.effect` payload, an optional `vcs.read`
probe, the current step and, once sent, the runner instance and time of
its dispatch. The stage, the status transition it serves (`sealing`,
`adopting`, `discarding`) and a `vcs_step` object timer commit in one
transaction. The object's alarm then records the dispatch, sends the step
as `TreeOperation { tree_id, operation_id: <operation id>/<step> }` on a
one-shot connection, commits the answer together with what it finishes
(the child's line create, the candidate, the adopt receipt, the
`discarded` row) and removes the stage, and only then acknowledges the
answer. A probe is a `BuildRead` asked once before the first send.

The alarm is the recovery path; reopen re-arms every open stage. A
dispatched step is resent with `replay` and its `age_ms`. A stored answer
settles it and `InProgress` waits. `NotSeen` from the instance the step was
dispatched to proves it never ran: it reruns under the next step. Another
instance's `NotSeen`, `Spent` or `Expired` cannot be learned: every stage
but an adopt reruns under the next step, and an adopt faults, leaving its
copy `adopting` and answering the adopter `recovery_required`. An
unreachable runner backs the stage off with a bounded backoff.

A forked child's line is created once its copy is minted; a failed mint fails
the attempt `mint_failed` or `mint_unavailable`. A child that ends in its copy
goes `sealing`, and its result mail, naming the candidate, is sent when the
seal is recorded; a copy equal to its base records no candidate and its pin is
dropped. An adopt probes that the adopter's checkout exists and lands the
candidate three-way; a conflict, a moved target or a refusal changes neither
checkout and restores the copy's status. A discard removes the copy, then
drops the pin of each unadopted candidate and its record. An adopt or discard
parks its call until the stage settles, and the tree answers it as a parked
wait's result.

A followup to an idle child in its own fork refreshes its copy first (section
6.8) unless `refresh=false`; `refresh=true` to a child sharing its parent's
checkout refuses `schema_mismatch`. The followup is admitted with room for the
report line, then parks on a refresh stage carrying the followup: its probe is
`prepare_refresh` against the parent's checkout, and a `Ready` plan is
recorded as the stage's `apply_refresh` with its dispatch, before the copy is
written; a plan with text conflicts carries their paths, and its settled
report is `merged`. Unchanged, skipped and conflicted preparations settle the
stage with nothing applied. A step whose outcome the runner cannot tell reruns
with `recover`, which finishes or abandons the plan from the copy's exact state; a
prepare interrupted before its plan was recorded is asked again. Once the
stage settles the followup is admitted again and sent, its report after the
message in the child's Start and in the parent's receipt as `refresh`. An
apply that ends `recovery_required`, or fails without proving it wrote
nothing, refuses the followup `workspace_recovery_required`, sends nothing and
keeps the copy from reclamation; a later followup prepares again. While a
background job or process session runs on a line rooted at or under the copy,
the runner answers `prepare_refresh` skipped without reading the copy, and the followup is sent
unrefreshed.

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

**Agent transcript.** A root attachment can open the transcript of one
nonroot agent of its tree at a time, any status; opening another replaces
it. The view reads the rows the tree projects for that agent's own
conversation, in the same transaction as the tree revision, with the keys,
redaction and bounds of root rows (chapter 02 section 2.6). An agent whose
projector position has not moved since the last read is answered without
reading rows; a change confined to the open tail is sent as a patch, and
any other change, or an oversized patch, as a new baseline. A resync sends
a baseline. Child updates do not change the root transcript, usage or
control.

**Cross-runner copy.** The runner serves Git-only copies between runners: it
pins the parent's live content as a base snapshot, bundles it, and the
receiving runner writes the bundle's chunks, checks its SHA-256 digest and
applies it into the tree's mirror repository; a sealed candidate travels
back the same way, and the relaying host stores no bundle bytes. No hosted
tree issues these verbs: a hosted fork is minted only on the session's
runner (section 2).

**Child retirement.** A retired child (section 6.7) is a bounded record,
not an execution target; a spawn never reuses a retired child's id.

## 17. Known limits

Cards omit depth remaining and timing (section 1.1). A schema fingerprint
is an admission check, not recovery authority (section 14). Fork checkouts
use independent build state; cache/locking tradeoffs are in section 6.6,
not an isolation guarantee.
