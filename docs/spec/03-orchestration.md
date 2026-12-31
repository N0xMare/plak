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
learn. Deeper delegation needs both reachable templates and a
[depth bound](07-config-reference.md#3-the-settings-document) that admits it.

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
line reads them from the settings revision its tree pinned. Spawn, card
rendering and binding all take authority from that same digested roster.
Every effective orchestration bound is part of epoch authority. Only the home's settings
document sets orchestration bounds (chapter 07).

Home resolves the selected profile against the settings revision pinned at
creation. Missing templates refuse creation. Later settings changes affect
new sessions only. Remote paths never cause host-side project discovery.

The caller's epoch owns spawn authority. A child inherits the caller's
epoch at spawn and keeps its own card, tier and turn bound for
bind and followup. Its card sets composition; omission pins FollowCatalog,
not the parent's composition. The saved parent composition matters only for
an untemplated bind. The root follows the current epoch for its bind, profile
and per-prompt attempt bound; housekeeping uses that epoch. Open verifies all retained digests and refuses missing
epoch references. A spawn on a frozen card that names a runner refuses
`mint_unavailable`; the spawn's `machine` places a child (section 2).

A hosted fork seeds a separate root-only tree from the source line's exact
head and history commitment. It keeps the source's frozen profile, the account
its root runs on, its settings revision, runner and workspace. Children, mail and candidates stay
with the source. A different profile requires a new session. Compaction is
a separate operation. A library rebind does not select a new hosted profile.

Product binding admits each card's account and model at the product
boundary. The tree classifies an account by kind and keeps the full named
reference. It never parses provider names, admits unenrolled siblings or
falls back. A root-only account change moves only the line binding, not
the card roster or epoch; the root receives its own exact runtime admission.
It leaves every existing child on its account, and the root's first turn after
it names both accounts (chapter 02 section 4.4.1).
A child controller provides only its declared bind, mail,
cancellation and recovery services; an undeclared service grants none.

## 2. Tiers and workspaces

Spawn requires a template and a nonempty prompt; omissions are diagnosed
before execution. Tier is `read_only` or `mutate`, defaulting to the template
ceiling; clip a higher request to the ceiling rather than refuse, and report
the effective tier. `read_only`
omits workspace writers in Direct and nested menus and fence hidden
invocations. Instructions follow the filtered catalog, which still passes the
exact provider's admission check. Plans keep their canonical mutating
capability, and read-only Code Mode markers and granted topology names
remain. A tier is not a sandbox: both tiers allow processes with host
authority. A parent tier never limits child tier or adoption. A read-only
node with the adoption grant can land a child's candidate even though it
cannot patch the checkout with file tools.

Inherit (default) shares live cwd; fork mints a mutable worktree at either tier.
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

Hosted children use their card's composition when it specifies a concrete mode,
otherwise their own presented composition. When the card follows the catalog and
the child has not yet reported, it falls back to a same-account, same-tuple peer
that follows the catalog and has reported, then to the model's catalog mode
(`CodeModeJs` for `CodeModeOnly` API rows, else `Direct`); cards without
`FollowCatalog` fall back to `Direct`. OAuth re-resolution follows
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
operations cannot dispatch. A child line refused before its first turn
fails its attempt `line_refused` with the line's reason (section 14.2).

## 3. Grants: which tools a node sees

Compile grants, never show then deny. Root carries `may_spawn`; a child
carries it only with a nonempty menu and depth remaining. `spawn_agent`,
`wait_agents` and `stop_agent` require it and remaining depth; spawn also
needs a menu. `list_agents` and `message_agent` require it or peers;
`apply_agent_changes` requires it, and adopting also needs `may_adopt` (root
or an eligible template). `submit_result` compiles only on a child whose
current attempt has an `output_schema`, with that schema as its arguments.
Every node, children included, gets `list_machines`; a line created before
it keeps the tools it was created with.
Recovery has no model slot (section 14.2). The topology paragraph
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

Exact reopen and compaction keep the runtime's frozen outer and nested
presentations. A fork builds its new root from the pinned profile. New
children use their frozen cards. Executors are current, independently
identity-checked code; old schema inputs are not upgraded in place.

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

### 4.2 `list_agents`

One call returns one bounded page: unfinished agents in tree order, then
finished ones, most recently ended first, after `offset` and up to `limit`
rows. Closed agents are left out unless `include_closed`. A page stops before
the protocol's byte cap and reports `total` and, when more remain,
`next_offset`. Rows name status, template, bounded description, tier,
machine, workspace path, parent, attempt and its status, failure kind, fork
and unadopted candidate. List names a machine by its current pairing, else
by its saved runner id.

The page also previews the caller's unread mail, bounded in count and size.
List does not acknowledge mail.

### 4.3 `message_agent`

Send bounded nonempty mail to a peer, never self. The host picks the
delivery: a direct parent's message steers its running child within the
current turn and re-tasks its idle completed, failed, interrupted or
recovery-required child on a new attempt (section 5.3); any other message waits in the recipient's
inbox. Default purpose is coordinate; only reply requires a valid reply link
and others refuse it. Only the host authors Result. Refresh applies only to a
re-task: it is opt-out for eligible Git live forks, and explicit true on an
ineligible copy refuses (section 6.7).

A receipt identifies the mail and started, queued or steered disposition,
plus any bounded refresh notice. Reports on refreshed/skipped/conflicted
copies ride the child's Start and count against queued bytes, not the sender
body. Replay preserves the notices without redoing the refresh. Only the
send that opened the attempt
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

Plak's wait names only children, or implicitly all pending ones; check
distinct bounded targets and clamp positive timeouts. Process await stays the
pack's own tool. A bare wait refuses `no_pending_children` when it has no
pending children and no unread mail.

Wake on a newly settled attempt, a question, a reply, urgent mail or the
deadline. Deferred mail rides the next return; if it is all a bare wait has
pending, return it at once. Sealing has not settled; interrupt settles
without result. Timeout is not cancellation. Rows name each target's status
and, for a settlement delivered now, its attempt: status, output, candidate,
block reason, failure and usage.

Bare wait delivers each new settlement once to this caller. Submitted,
Completed and Adopted of the same attempt share one delivery; other
transitions do not. Named waits immediately reread an all-delivered set, but
a delivered row does not wake a mixed wait. Any API acknowledging a matching
Result marks delivery, and that witness survives reopen.

**Output budget.** `WAIT_OUTPUT_BYTES` in `plakd-core` bounds the serialized
result. Always return row skeletons. Budget whole serialized items in order:
new settled outputs, mail, then named output rereads. The first item is whole
even over budget; later outputs may be skipped, while plain mail stops at the
first non-fitting envelope. Pair a Result envelope with its output regardless
of mail order; a Result represented by its row renders only identity.
Withheld output retains its delivery and Result obligations; withheld mail
stays unread. Name the omitted counts in the receipt. Nothing acknowledges
mail that arrived outside the returned batch.

An await that consumes mail or delivers a new settlement saves one receipt
under its call id, with the consumed mail and new delivery marks. These marks
become final only when the caller's branch proves commitment. Same-turn
replay reuses it; pure timeout or other wake without consumption does not
save one. Use the terminal fact, not the failure kind, to tell whether the
exchange closed: completed, cancelled, driver-closed failures and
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
  them for its closure. Restore from saved snapshots even if ordinary read
  history was pruned; never remove other callers' receipts.
- A cell's wait still pending at its turn's terminal is retired, and the
  line answers the cell's call `wait_caller_settled`, so the cell does not
  wait on; the watched children's results reach the idle caller as mail.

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
same-branch services.

Cleanup waits for a child-minted copy's placement and never removes a
workspace the child only inherited.

### 4.6 `submit_result`

Only a child whose current attempt has an `output_schema` is offered
`submit_result`. Its arguments are the result object itself, with no token;
the host binds it to the caller's current attempt. The root, a freeform
attempt and an attempt that already submitted refuse it; a schema mismatch
names the failing rule. The submission is recorded on the attempt, so it
survives a reload, and the receipt identifies the attempt, not a candidate
before seal. See section 5.2 for settlement.

### 4.7 `apply_agent_changes`

`action=adopt` lands the candidate of the named forked child's latest sealed
attempt, unless it was adopted. A seal that left no candidate (sections 6.4
and 6.5) leaves nothing to adopt; an earlier candidate is never landed in its
place. See section 7 for authority and conflicts. Running jobs do not prevent
landing. Return exact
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
waiter have ended, even after a terminal clears the active-turn view.
Drop the copy base, not independent retained candidate pins. Failed automatic
prune restores prior status and faults the root, not closed nodes; retry on
reopen. An old discarding row whose occupants closed can be retried once per
process. Already absent Git directory and registration count as removed;
discard proves existing namespace and copy-pin ownership before unregistering
and removing only a provably owned copy directory under the launch checkout
(never a symlinked, redirected, unpinned or foreign directory), drops the owned
branch, and releases the base pin last.

### 4.8 `list_machines`

Read-only, without arguments. Home answers it, not the tree: each paired
machine with its state and reason, what it is, its use and free CPU, memory
and GPU memory, this host's working sessions and the age of the reading. It
reads the last report and never makes a machine report more often. It names no
process, and a missing reading is null. Plak ranks and reserves nothing: two
agents may choose the same machine.

### 4.9 Error codes

`TopologyErrorCode` in `plakd-wire-types` owns the closed wire vocabulary.
Unknown spellings do not deserialize.

## 5. Attempts

The attempt owns submission, turn, failure, block reason, usage and
candidate, not the reusable node. Output is derived from its submitted
intent. Running/submitted are nonterminal attempts. Completed and failed
nodes are idle; closed and unresolved recovery-required nodes cannot run
normally. Finished-node accounting also includes those last two; an await
also settles on interrupted, never sealing.

### 5.1 `request_key` and spawn identity

A keyed spawn deduplicates independent calls using immutable admitted caller,
template, description, prompt, schema digest and workspace mode. An
explicit machine and workspace path are part of the keyed brief when
supplied; tier is not. Exact repeat returns the original receipt regardless
of current node or head; the caller's own key with a changed brief is
refused `operation_recovery_required`. A key is scoped to its caller, so
another caller's equal key spawns its own child and reveals nothing. A
missing identity needs recovery, not reconstruction. The call-id
request digest separately deduplicates retries of one call. Retasked attempts
retain their predecessor. Store admission is in section 14.

### 5.2 `submit_result` and `completed_without_submission`

An attempt with an `output_schema` takes its output only from a schema-valid
`submit_result`, never its last assistant text. A freeform attempt settles
completed when a turn completes with nonempty final assistant text, its
output that text stored as a JSON string; an empty final text settles
`completed_without_submission`. Persist anchored submission idempotently;
deleting its view and refolding recovers the same bytes. Submission alone
seals or pushes nothing. An interrupt preserves the attempt and its children.

A child whose turn completes while its own subagents are still pending or
running is asked to wait for or stop them before it settles. A schema attempt
whose turn completes without a submission gets a reminder, then a forced
Start. Both causes draw on one corrective budget of two rounds per attempt,
within the template's `max_turns`; force is a prompt instruction, not
request-level required tool choice. Exhausting the budget settles
`completed_without_submission` and still seals a copy; a spent `max_turns`
settles blocked on `max_turns`, keeping partial work. A child that settles
while work below it is unfinished closes that work rather than leave it
orphaned.

### 5.3 Re-tasking a finished child

Only the direct parent with grant, or the user (section 15.1), re-tasks an
idle completed, failed, interrupted or recovery-required child, by messaging
it; the new attempt
keeps the node's result schema and continues the child's conversation. The
prior attempt keeps its output, usage and candidate; an interrupted
predecessor stays cancelled without result. A forked child reuses its copy
without adopting, and eligible forks refresh before opening (section 6.7).

A followup admission refusal never opens an attempt or changes the prior
attempt's result. A child whose line stopped refuses
`recipient_recovery_required` with the line's reason; one that never produced
a session refuses `followup_closed`; one with an unstarted command, a running
interrupted turn or a workspace effect in flight refuses `followup_not_idle`;
a reclaimed, discarded or recovery-required failed-reclaim copy refuses `followup_workspace_gone`; and a spent
node, child or attempt bound refuses `spawn_budget`. Keep the frozen account
reference; do not move jobs or fail over.

Children use ordinary compaction at turn admission (chapter 01 section 10.3),
without a host idle fence. A failed attempt records a failure kind and the
host's reason, which its Result carries. Neither authorizes automatic retry
or rebind.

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

Mint over the parent's live snapshot, not launch HEAD. At either tier the
fork owns its branch. Only reclaim an orphan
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
retained candidate and adoption pins. Explicit discard relinquishes unadopted pins.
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

Follow [Git isolation](04-security-and-boundaries.md#26-plaks-own-git-steps)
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

Mint a new empty working-copy commit over immutable base F, which has the
parent's live tree and parent IDs, a sibling not descendant. Create F with
the new workspace and pin F. Ordinary parent edits/commits do not move the copy; rewritten ancestors can stale it.
An incomplete mint keeps its directory and reports recovery. Refuse a
standalone repository in place of a minted JJ workspace.

Verify existing namespace ownership, copy base pin and workspace identity
without creating claims, forget registration before deleting its directory
(keeping `.jj` until last so retries retain proof), then release the base pin.
Forget failure retains the directory. Abandon a synthetic base only when no
visible descendant needs it, never an input candidate. Replace a stale reused
base pin atomically. Remove and unpin require actual typed acknowledgement,
not scheduling.

Dirty/divergence probes never snapshot, initialize state or write index data.
Verify checkout and immutable trees; compare bytes when metadata is
ambiguous. Cache a verified stamp only outside timestamp ambiguity; skewed
remote filesystem clocks are unsupported. Dirty compares parent; divergence
compares exact base. Unexplained files, stale/sparse/conflicted state or
unproved parent merge never count as clean. The reclamation proof is not such
a probe: it records the working copy first (section 6.6).

### 6.3 When a seal runs

Reserve mint under lock, perform VCS unlocked, then commit or abort; a mint
reservation is not a visible admitted node. Seal similarly reserves under
lock, dispatches unlocked then publishes the result. Seal the minted copy
when its attempt ends, not at submission. This includes the final turn
ending, close of a running child, quota block, refusal and fail-closed
session materialization; partial work does not require a submission. A
bare interrupt does not seal. Close seals
only after the turn unbinds; a cancelling waiter seals only if already
closed. The terminal seal replaces any earlier seal of that attempt.

### 6.4 Divergence

Compare whole trees to the immutable mint/adoption base, including committed
work; commit/change-id churn is not divergence. An equal tree unpins the
candidate before reporting none. An unpin failure is not an empty seal. An
empty candidate means the copy's content matches the base.

### 6.5 A failed seal is a fault

A seal failure never yields a result claiming equal content. Seal once after
session settlement. The attempt keeps any failure it already has; otherwise
it records `seal_failed` with the cause. The node settles by its attempt's
status, its result carries the failure, and the copy is kept, not reclaimed,
so the work stays in the copy for inspection.

### 6.6 Idle copy reclamation

A fork whose occupants have all settled, with no open stage, mint or
unresolved command, is reclaimed once it has been idle for its epoch's
`workspace_idle_seconds`. An unsealed last
attempt seals first. The runner then proves the copy holds nothing beyond its
last seal, or its base when it has none, and removes it (`clean_removed`); a
copy whose coverage cannot be proved is retained and never reclaimed again,
while a copy whose removal failed or requires recovery is retained against both
reclamation and follow-up turns (its owner may still discard it).
The proof refuses secret, ignored and nested-repository content a seal does
not hold, other than the root build cache and Plak's own fence; on Git also
submodules and staged content that differs from the working tree. A JJ copy
has no index: its proof records the working copy as a seal does and refuses
any file outside that commit, and its removal is the discard's (section 6.2),
so commits it sealed stay visible in the repository's log. Candidate pins
survive removal, and a reclaimed copy is not re-tasked (section 5.3).

### 6.7 Live-fork catch-up

Only an idle Git live-state fork can refresh before followup. Rehydrate
first. Require no jobs, attached owned branch, no unmerged or independent
staged content. Inherited and candidate-minted copies never refresh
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
after identity.

A conflict changes neither checkout and refuses `merge_conflict` with its
paths; the adopter re-tasks the child to redo its work on its current state.

The tree remembers that refusal in one operation row until another adoption of
the copy starts, its discard starts, or its agent gets another task. The row
names the candidate and only informs: no decision reads it, and the adoption is
admitted as if it were not there. A node's `result` tells what became of the
candidate of its current attempt: `applied` once adopted, else `discarded` once
the removal of its copy is acknowledged, else `conflicts` while that row names
it, else `waiting`. While the copy is `discarding` its result is not
`discarded`, and nothing can adopt it. Home sends `result` only to a client that
named `agent_results`.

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
descendant.

## 8. Wait and pushed completion

Push at most one host-authored Result per terminal attempt, after seal for
copies and after turn end for inherit. An interrupt or close sends no result.
Include attempt, status, sealed candidate, block reason, failure kind and
reason, and a bounded first-line excerpt, not full output. A Result that does
not fit the parent's mailbox is dropped and the attempt records
`result_undelivered`; wait still has its result (section 4.4).

An idle root wakes only on unread Result or Question mail. While any root
command is unresolved no other wake is staged, so a burst coalesces into the
wake already on its way. A user prompt always wins; a busy root, an
unresolved root command, a closed or recovery-required root, wake
suppression or a pause prevents waking. Other mail rides the next admission.
A wake is a host-authored instruction to continue, not a user transcript
row, but its mail has a tree notice for each message like that of any other
command. An interrupt or typed root quota exhaustion suppresses wakes until the
next user prompt, not quota reset, and keeps mail unread. The host neither
limits consecutive wakes nor saves their count; each wake requires new mail.

The tree stages a wake in its outbox in the transaction that records it, and
an undelivered wake is redelivered without consuming mail or pausing
(chapter 02 section 4.8). Root and child use one hosted command ledger.
Before dispatch, commit exact command identity, bytes and selected mail; a
command intent never changes (section 14.3). Bound command intents and refuse
at capacity, never evict unresolved work.

Select unread mail in arrival order under prompt budget. Escape contents and
use host-owned attributes; introduce nonempty appended batches as untrusted
data, not instructions. A transcript finds a batch by the messages its
command's record names, never by its text alone: a frame that a user or an
agent wrote stays text. A root prompt that fits only without mail carries
none. Feed acceptance acknowledges the batch, rejection releases it, and a
wake withheld before its turn returns its mail to unread. Corrective and
mail Starts name their triggering mail; the parent's mail is framed as
assignment and others as escaped, untrusted blocks. What else the child has
not read rides along.

## 9. Interrupt, close, and resume

A root interrupt cascades to running descendants, does not close or spend
their attempts, and reports how many are interrupting. The cascade reaches
each child line as a control in the tree's outbox; the requesting path does
not wait for release. An interrupted child keeps its attempt without a seal,
result or failure. A message from its parent or the user re-tasks it on a new attempt
(section 5.3).

Close permanently ends the node and descendants but retains rows and sealed
candidates. A close the child's line refuses leaves it `recovery_required`.
Closing the last child leaves live idle delegation. Only stop-all stops
delegation for the current root turn; spawns, sends and waits refuse
`grant_denied` while the tree is terminal. The next user prompt restores
delegation. Keep roster, epochs and rows.

## 10. Capacity, quota, and usage

### 10.1 Refusal precedence

Spawn and re-task check the caller's epoch bounds: live nodes, including the
root, against the node bound; the caller's live children against the child
bound; and attempts started since the latest user prompt against the attempt
bound. A node stops counting once it settles (idle, interrupted, closed or
recovery-required). A spent bound refuses `spawn_budget`, and a full command
ledger refuses `capacity`; spawns never queue. Configuration bounds and
defaults live in code (chapter 07); out-of-range writes refuse with the key,
not a clamp; tree API cannot raise them.

Each line's session store is its own (chapter 02 section 2.2), so a child's
storage pressure does not draw on the root's store.

### 10.2 Blocked and failed attempts

A provider quota refusal blocks the attempt on `quota_exceeded` and fails
the node, naming the account; the parent's Result carries it. A spent
`max_turns` blocks likewise, keeping partial work. Any other failed turn
fails the attempt with a failure kind and the host's reason. Retries within a
turn follow chapter 01; the tree never retries a failed attempt or spends
another account's quota without user instruction.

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

## 11. Code Mode cells

JS and Python cells expose only granted nested topology names. L0 never
counts topology calls; topology identity deduplicates their effects.

## 12. The copy shim

The runner supplies the process prefix when it opens a workspace: a minted
copy, or any root holding a `.plak/bin` shim, runs with `.plak/bin` first on
PATH, a JJ copy also with the discovery ceiling, and a known copy missing its
shim is refused. A login shell reapplies
the prefix after profile scripts, preserving base PATH, not containing
profile execution. Discover the real binary without recursing into another
shim. Installing a shim records its SHA-256 in the copy's own administrative
directory (its Git directory, or `.jj` for a JJ copy), outside the checkout
and removed with the copy, then atomically installs the current render.
Reclamation accepts a shim whose bytes match its record. A copy with no
record passes only when its shim equals the current render, and gets its
record then; any other content under `.plak/bin` is refused with a detail
saying the copy must be remade, and the copy is retained. A build that stops
accepting a shim that earlier builds installed deploys only after the
operator confirms that no workspace root on any runner holds a copy under
`.plak/worktrees/` or `.plak/workspaces/`.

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

A hosted tree runs no `on_mint` hook: hosted templates carry none, and a
spawn of a template that sets `requires_native_mint` refuses
`mint_unavailable` (section 14.4).

## 14. Persistence, reopen, and recovery

Tree and product session intents, feed-derived views, and external-effect
records live in the Tree object's storage (chapter 02 section 2.2); runtime
authority remains in each line's session store. The product's account
choices and root continuation inputs belong to chapter 02 sections 2.6 and
4.4.1.

Save proves custody, CASes the tree revision and writes only its changed rows
in one transaction, never held through runtime or workspace I/O. A save that
changes no revision writes no tree rows; crash outcome is old or new.
Imports and recovery use fenced save/delete, not raw codecs. A deleted tree
refuses later saves; ids are never reused. Schema admission and revisions
follow chapter 02 section 2.2; generation cuts follow chapter 00's
persisted-version rule. Custody is defined in section 14.4.

A read-only child transcript can fall back to an unsaved fold on a busy or
full projection write. The fallback does not advance the saved cursor.
A child conversation whose node has no active turn and is not sealing, or
whose node is gone, saves no open turn: such a fold is served unsaved, and
each tree save deletes its views that still hold one, but for the host's own
rows, which no feed record brings back.

### 14.1 Reopen

Restart is release and recovery, not reversible step pause. Stored
`restored_paused` and `interrupted` tree admissions read as live; do not
write them again. A new activation rebuilds its wait, stage and reclamation
timers from durable rows, never rejoins a turn, and reconciles each
outstanding message, runner operation or line terminal by its stable
identity (section 14.4). Stored loss, handoff and stop causes still read;
the host writes only operator causes.

### 14.2 Settling `recovery_required`

A child becomes `recovery_required` when its line refuses, a command's
outcome is unknown, a staged command can no longer run, or its line refuses
a close. A child line never recovers by itself. When the line stopped, the
attempt records failure `line_refused` with the line's reason, and a message
to the child refuses `recipient_recovery_required` with that reason; close
it or spawn a new agent. A message from its direct parent or the user reopens
any other recovery-required child on a new attempt (section 5.3). The tree
first has the line recover: the line sends every record the tree lacks,
reopens its session, which closes the turn, and then names the attempt it
serves. Only then does the attempt's Start go out, bound to that attempt and
to the head the tree has by then. A line that cannot recover, or whose feed no
longer keeps those records, stops the child with a reason. Once a turn of the
child ran again, later messages start it like any other child. A child line
refused before the first turn of an attempt fails that attempt `line_refused`
instead, and its Result reaches the parent; a message to it refuses in the same
way if the child has a session. The topology shows the reason as the node's
fault. A root line the operator reopens takes commands again.

A line from before the recover control refuses it. A rollout that such lines
can outlive first deploys a build whose trees do not send it (`SENDS_RECOVER`
in `plakd-core`, `hosted/cloud/tree/coordinator.rs`); those start the message
at once on the head the tree knows. A later build sends it. A line refuses a
start on a head it has left, and that start never runs: the tree records the
refusal, so the next message opens an attempt again. One that the user sent
while the start was on its way does so at once, or, under a tree that does not
send the recovery, with the next delivery to it or once a later build opens it.
A start without an answer, or one the line accepted, holds its attempt. A tree
that opens a store without that record takes it from the line's receipt.

### 14.3 Intents, views, and the tree projector

Plakous feed facts are session authority (chapter 01 section 5.11).
The tree persists immutable requests/decisions, rebuildable views and
external-effect records, not another runtime log. Code owns the SQL row
and payload inventories (`plakd-core`, `orchestration/store/schema.rs`).
In particular:
- Genesis/epochs, spawn identity, grants, attempts, mail and prepared
  commands are intents. A command intent never changes; what became of it
  (accepted, rejected, its turn) is a view of the recipient's feed, or of
  its line's receipt when the line refused it, and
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
records and settles the node `recovery_required`. Once such a node can run
again, the tree answers a page that starts past its cursor with the last
record it has, and the line sends every later record again from its store. It
asks only a line whose page says that it resends, and never for a stopped
node, so a record that is refused again stops the node again. A line whose
feed no longer keeps those records sends the rest without that offer, which
the tree refuses. The tree also answers a root line that recovered with its
last record. The session projector
(chapter 02 section 2.6) derives the views; the tree then joins the page's
facts in order: an accepted command acknowledges its mail and binds its
turn, which moves a `pending` child to `running`; a committed tool result
settles its topology receipt; a turn terminal settles the attempt (section
5.2), and a child that settled with unfinished descendants closes them.
Each checkpoint advances the node's head. Views, cursor, tree rows and wait
settlements (section 8) commit in one transaction.

A line also reports the warnings of its session: the skills its listing left
out, and a compaction that failed. The root's are operator notices. A
sub-agent's are rows of its own transcript, after the rows of every record
applied by then, once per message, and they leave the cursor where it is. A
page that comes while the tree has no answer to the line's creation is sent
again, whatever became of the sub-agent since.

### 14.4 Hosted placement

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
head, the replay account and model, every segment identity in order, each
named value's canonical bytes and any carried terminal background-process
notices, and not the destination create operation. The new line fetches the export from the source line and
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

A session created to clone its project's repository opens a clone stage with
its genesis. The stage's row, `clone_repository`, is the first of the root's
transcript and is updated in place. The root's line is created once the clone
is there; prompts sent before wait in the tree, and the session reads busy. A
clone that fails, or a runner that does not advertise `workspace-projects`,
puts its reason in the row, creates no line, withdraws the waiting prompts
with a notice and leaves the root `recovery_required`. The session can be
deleted while its clone runs: no line is created. A clone that no runner was
sent is taken back in the same transaction, with its timer, and one that a
runner proves it never ran is not sent again; a clone that still finishes
stays on the machine.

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
6.7) unless `refresh=false`; `refresh=true` to a child sharing its parent's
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
whose coverage cannot be proved is retained and never reclaimed again, while
one whose removal fails is retained requiring recovery and refuses
`followup_workspace_gone` until explicitly discarded.

## 15. Operator topology requests

[Chapter 02 section 4.3](02-plak-product.md#43-topology-and-call-detail)
owns the wire path: operator topology requests travel through Home's
durable outbox to the owning tree. Tree snapshots expose bound facts
without defaulting missing data. Refresh observes; interrupt is this-turn,
close is terminal-subtree, and stop-all closes nonroot work in postorder
(section 9). Interrupt and close of a node are checked against the attached
node's topology grant. This is not a second control plane.

### 15.1 Messages from the user to a sub-agent

Any attached root connection can message any nonroot agent that is neither
closed nor closing, unless its session is being deleted. The tree takes the
messages in the order Home reserved them, and the client draft id admits each
one once (chapter 02 section 4.3). One transaction saves the message, the
notice of it and the line about it, so none exists without the others.

A message steers the turn its recipient is working in. A completed, failed,
interrupted or recovery-required agent starts its next attempt with it on the
same conversation, under section 5.3 without a refresh and without the
attempt budget. Otherwise it waits: for a turn that is starting, a result
that was submitted, a seal or an interrupt to finish. Each message is one
command and never part of a mail batch, and one that a turn ended without
reading starts the next. A command that joins a running turn expects the
attempt and no line head, which that turn's own commits move. It names its
turn, and the line refuses it for any other turn and for one told to stop, so
a late copy is never read twice.

An attempt started for messages carries the oldest unread one, and the rest
join its turn. The carried message starts no other attempt. The one that
caused the start still can, unless an earlier start had already carried the
oldest, so a start that keeps failing is not repeated without a new message.
Stopping the agent keeps the messages it has not read by then from starting
any; they reach it in order once something else does. A message sent after
the stop starts the next attempt. An agent that can never run again refuses
with the reasons of section 5.3. The user's unread messages have the bounds
of an inbox but take none of its room.

The recipient reads that the user wrote to it directly. Its transcript shows
the user's words alone, with their send time. No other row there has one, and
each message's is later than the one before.

The agent that started the recipient is told, and no other. The notice names
the recipient and says that the user wrote and that it is for information
only. It quotes up to 500 characters whole, and of a longer message the
first 300 and last 150 with the number left out; no model writes it. A
parent working in a turn reads it at its next step, one parked in
`wait_agents` when that wait ends, and an idle one with its next turn. It
never starts a turn, ends a wait early or wakes the root. A parent whose
inbox has no room is not told. Its transcript has one line for the message
either way, which then says so.

## 16. Hosted tree access and child retirement

**Agent transcript.** A root attachment can open the transcript of one
nonroot agent of its tree at a time, any status; opening another replaces
it. Any number of attachments can have the same agent open, each with its own
place. The view reads the rows the tree projects for that agent's own
conversation, in the same transaction as the tree revision, with the keys,
redaction and bounds of root rows (chapter 02 section 2.6). An agent whose
projector position has not moved since the last read is answered without
reading rows; a change confined to the open tail is sent as a patch, and
any other change, or an oversized patch, as a new baseline. A resync sends
a baseline. Child updates do not send the root transcript again or change
its control.

An attachment whose client named `agent_updates` also gets the text the open
agent is streaming, as the root's streams (chapter 02 section 4.8). The text
is a live row of its own, appended from the bytes that attachment was sent.
The tree says whether a reply is still live: its turn runs and no saved row
holds it. The patch that saves the reply, or follows a turn that ended
without saving it, deletes the live row, so the text shows once. A baseline
drops it, and a reply still streaming then starts again whole. A request sent
again after its reply broke off starts a new live row, empty until the new
text comes, and the old one goes; the root's transcript does the same.

**Agent activity.** While a turn runs, its line tells Home what it does now
as one redacted line, such as `Running cargo test`, with the turn and the
calls started so far, and clears it when the turn ends. Home keeps the latest
of each line in memory only. It is not a tree fact: it moves no revision and
is lost with Home's activation until the line's next change. Every agent tree
Home sends carries it as `live_progress` of the agents with an active turn.
Between trees, a client that named `agent_updates` gets `agent_activity` with
the agents that changed. Home gathers the changes of a tree's agents for half
a second and sends them as one frame, and never resends the tree for them.

**Agent tree updates.** Home sends the tree whole, and beside it the usage of
every agent, so many busy agents could fill a slow connection with them. The
first change goes out at once. What was sent then holds the next back on that
connection for a millisecond per 50 bytes, after which it gets the newest
only: at most 50 kB a second, whatever the agents do. Each connection waits
for what it was sent alone. A tree the client asks for is sent at once, and
the wait then runs from that one, so asking again does not add to it.

**Cross-runner copy.** The runner serves Git-only copies between runners: it
pins the parent's live content as a base snapshot, bundles it, and the
receiving runner writes the bundle's chunks, checks its SHA-256 digest and
applies it into the tree's mirror repository; a sealed candidate travels
back the same way, and the relaying host stores no bundle bytes. No hosted
tree issues these verbs: a hosted fork is minted only on the session's
runner (section 2).

**Child retirement.** A stored retired-child record is not an execution
target; a spawn never reuses its id.

## 17. Known limits

Cards omit depth remaining and timing (section 1.1). A schema fingerprint is
an admission check, not recovery authority (section 14). Fork checkouts use
independent build state, not an isolation guarantee.

JJ copies mint, seal, adopt and reclaim, with these limits: refresh is
skipped (section 6.7) and cross-runner transfer is Git only (section 16). A
checkout with both `.git` and `.jj` is treated as JJ.
