# Agents and orchestration

A plakd session starts with one agent. If you give it a working set of templates
and permission to spawn, it can hand pieces of the job to children. By default
they share your checkout; pass `workspace=fork` to mint an isolated copy and
later fold sealed edits back with `adopt_candidate`.

Configuration files define templates and the working set. Host clients can
use the confirmed configuration and template operations.

## Templates

An agent template is one flat TOML file, named by its filename:
`~/.plak/agents/<name>.toml`, or `<project>/.plak/agents/<name>.toml` for
templates that travel with a repo. A project file wins over a user file of the
same name.

```toml
# ~/.plak/agents/review-claude.toml
account = "claude"
model = "claude-sonnet-5"
effort = "low"
composition = "direct"
description = "Claude reviewer that reads and reports"
access = "read-execute"
```

A template names an account and a model, never a credential. The fields you will
reach for first:

| Field | Meaning |
| --- | --- |
| `account`, `model` | The binding. Required. |
| `effort`, `composition`, `protocol`, `service_tier` | Model options and tool composition. `composition = "native-ptc"` is the vertical's own programmatic tool calling, enrolled today only for Codex Code Mode; a card on another vertical is refused, so use `js-ptc` or `py-ptc` there (see [Providers and accounts](providers-and-accounts.md)). |
| `description` | The card the spawning model reads. Required for anything in the working set or in a `spawns` list. |
| `access` | `full` or `read-execute`. Default `full`. `read-execute` omits dedicated file-edit tools but still permits shell commands. |
| `tools` | Optional tools by name (`web_search`, `fetch_url`, `mcp:github`, ...). Default `[]`. A child gets exactly its own template's list, whatever its parent has; see [Configuration](configuration.md#optional-tools-and-mcp-servers). |
| `spawns` | The templates this agent may spawn when it runs as a child, e.g. `["worker", "reviewer"]`. Default `[]`: a leaf with no `spawn_agent`. |
| `may_adopt` | May it adopt a child's work? Default `false`, and requires `spawns` naming another template. |
| `delegation` | `explicit` (default) or `proactive`. |
| `show_model`, `cost_tier`, `max_turns`, `on_mint`, `[env]` | Optional extras. |

For a Codex subscription template, set `service_tier = "fast"` or
`service_tier = "ultrafast"`, or omit it for Standard. Run
`plakd models <account>` to check the tiers offered for the exact model and
account. An unavailable tier is refused, not replaced with a different one.
Set the tier in the template file or send a confirmed `template_put` change
to `service_tier` through the host console. Select that template with
`root.agent` or a profile. The session model picker can also select Ultrafast
where the catalog offers it.

`config.toml` holds no templates: an `[agent.<name>]` block there is refused at
load with a message to move it into `agents/`.

## The working set

`config.toml` picks the root template and the roster:

```toml
[root]
agent = "hub"

[roster]
working_set = ["hub", "implement-grok", "review-claude", "explore-luna"]

[orchestration]
transient_resumes = 1 # 0 disables automatic continuation after transient failure; maximum 2
subagents = true

```

`[root] agent` is the template a new session binds. With no `[root]`, a new
session has no root template until you configure one or save a host profile default.
`plakd run` and `plakd agent` take the tuple from their own flags when those
flags are set.

`[roster] working_set` is the list of templates **the root** may spawn — at
most five, no duplicates. Every child spawns from **its own template's
`spawns` list**, minus its own name, so a template cannot spawn itself and a
template with no `spawns` is a leaf. Nesting is declared up front: a `hub`
child with `spawns = ["implement-grok", "review-claude"]` can spawn exactly
those two, whether or not they are in the working set. A name in a `spawns`
list must be a template file with a `description`; a typo is a load error.
Cycles are allowed, and `[orchestration] max_depth` ends them. The root
template's own `spawns` only matters where that template is spawned as a
child.

`[orchestration]` holds the tree budget: `subagents`, `max_depth`,
`max_children`, `max_nodes`, `max_attempts`, `require_review_evidence`.
`[turn] auto_continue` controls idle wakes. Interactive roots may end a turn
while children run; the host wakes them with results or questions when
auto-continue is enabled.
Use `wait_agent` when a result is needed before continuing the current turn.
Children never need to sit in a wait either: a child whose turn ends without
`submit_result` while its own background processes or children are still
running is *parked*, not nudged. It keeps its attempt, shows `waiting_on`
(for example `{processes: ["p3"], agents: ["c2"]}`) in its parent's
`wait_agent` and `list_agents` rows, and is woken with a new turn when one of
those processes exits, when its children report or write, or when its parent
sends mail. Mail or a result that arrives just as a child's turn ends also
wakes it instead of costing a submit reminder. Every wake turn counts against
the template's `max_turns`; interrupt or close a parked child as any other.
`plakd run` keeps waiting for a parked child and names it on its waiting line
(`c2 (parked on p1)`), `plakd agent` tree rows carry `waiting_on` (`[]` when it
waits on nothing named yet). Mail to a child whose attempt already submitted, sent as its last
turn ends, is refused `recipient_attempt_terminal` rather than left unread. Mail
to a child you just interrupted, while its turn is still stopping, waits for the
stop and then starts the child's resume turn; several such messages start it
once, and the others reach the resumed turn as follow-ups. A `followup` sent
while the child's previous turn is still being released waits for the release
and then starts the new attempt. Cancellation or slot-wait expiry before
runtime submission withdraws the new attempt when its session has recorded
nothing since opening; the child keeps the attempt it had. If withdrawal is
refused, the attempt is retained and an unbound opening needs recovery.
Cancelling the send while its submission is in flight also leaves the new
attempt held for recovery, not running without a Start. The send's wait budget
never cuts a submission in flight: a Start that is admitted late is delivered
late, and the child keeps running.
After a
restart, a parked child is interrupted (owner lost), keeps its attempt and is
held: it waits for an explicit resume operation (JSONL `resume`), which continues it once with a new turn. Its parent can instead
supersede the held attempt with `purpose=followup` and `acknowledge_recovery`
set to its current `attempt_id`; plain mail or followup does not clear the hold.
When the session opens, one warning lists everything the lost host left held
(the root's turn and each held agent with what it was doing). A root
`resume` operation resumes all held work. A parent's `wait_agent` rows say why a child stopped
(`cause`, for example `owner_lost`) and whether its continuation is `held`,
`pending` or `running`, and the parent's next turn gets one `[harness]` note
naming the children the loss interrupted (once per run of plakd; a handed-off
child is not named).
Under `plakd host`, by default (`[host] resume_after_loss = "continue"`) such
children continue once by themselves; `"hold"` waits for your Resume, as
embedded faces do when the key is unset. One whose wake was still pending rejoins that wake instead.
A Resume for a child that is already due to continue, for example after a
planned handoff, reports that it is already continuing and starts no extra
turn. JSONL roots and roots with auto-continue disabled must use `wait_agent` to learn child results before
ending a turn. An idle wake
failure pauses auto-continue, emits an error note and leaves the host attached;
child mail remains unread until an admitted turn consumes it. A busy or
unavailable session store, or a busy product store, does not pause it: the wake is retried, then
re-armed every 60 s. Each
bound is a closed range up to its built-in ceiling; anything outside it is a
load error. Full key list and defaults in
[configuration](configuration.md). `max_nodes` counts live nodes, so closing a
finished child frees its slot, and `max_attempts` counts attempts within one
root prompt; neither is a lifetime total.

A root can hold up to 64 direct children: raise `max_children` (up to 64),
`max_nodes` (up to 65, the root plus 64) and, for long fan-outs,
`max_attempts` (up to 256). The defaults stay at 8, 32 and 64. However wide
the tree, `max_concurrent_requests_per_account` (default 8, up to 64) caps how
many model requests one account has in flight across the root and all of its
descendants. Extra requests wait their turn instead of failing: the status
line says `waiting for a codex slot` (for whichever account is full), a
waiting child's Agents-tab row says the same, and JSONL hosts get a
`model_request_queued` line. Interrupting or closing an agent ends its wait.

A parent that calls `wait_agent` with no `agent_ids` gets each child's result
once: every call returns when the next child settles, and after the last one it
answers `no_pending_children`. Naming `agent_ids` re-reads a child's row at any
time when every named row has already been delivered. A mixed named wait parks
for children that have not reported instead of returning repeatedly for an
already-delivered child. Results consumed by a wake or user turn also count as
delivered. One wait return is bounded to 256 KiB: past that, the remaining
results and mail stay pending, the return lists them under `omitted`, and the
next wait returns them at once. `list_agents` rows carry 1 KiB previews of a long prompt or result.
Result notices include the full output's `output_bytes` and whether the excerpt
is `output_truncated`; name the child in `wait_agent` for its full output.
Model mail accepts up to 16 KiB, while `list_agents` inbox previews remain 2 KiB.
Pending mail returned by `wait_agent`, and mail delivered into an agent's turn,
retain the full body. Omitted message priority steers a running direct child
(`urgent`); other recipients default to `deferred`. Set `deferred` explicitly
to queue mail instead of steering.

`list_agents` and host tree views also show per-attempt compaction counts
(committed, failed, no-eligible) and the latest committed pass's measured input
before/after. These are derived from the retained child feed, not billed token
totals; `complete=false` / `retained only` means retention prevents a complete
reconstruction. Peak input is not shown. A failed fork's `context_exhausted` or
`turn_failed` message names its sealed partial candidate and gives a fresh
`spawn(inputs=["cand-<attempt>"])` handoff recipe. Use a fresh child with a
brief of completed and remaining work, not a follow-up into exhausted history.
Delivered settled children release their direct-child slots without losing
adoptable candidates; the running-agent limit applies across the tree.

## Tiers

A spawn asks for a **tier** (what the child may do) and optionally a
**workspace** (where it sits). The requested tier is clipped down to the
template's `access` ceiling. Omit `workspace` or pass `inherit` to share your live
checkout. Pass `workspace=fork` to mint an isolated copy (a git worktree or jj
workspace when the child may write; otherwise a disposable snapshot).

| Tier | File writes | Process / shell |
| --- | --- | --- |
| `read_only` | No | Yes |
| `execute` | No | Yes |
| `mutate` | Yes | Yes |

`read_only` and `execute` children are not shown file-writing tools, in either
Direct calls or nested cells. They can still use their pack's plan tool
(Claude's pack has none) and granted agent tools. Shell commands remain unconstrained: these tiers are not a sandbox.

A session recorded under a different occupancy policy or native exec
description cannot be exactly reopened by this build. It moves by explicit
export/carry into new bindings.

Default: children share your checkout. Give them file-disjoint work, or run
writers in sequence. Fork when more than one child must write at the same time,
or when the work should stay off this checkout.

Isolated copies live at `<project>/.plak/worktrees/<tree8>-<agent_id>` (git,
branch `plak/<tree8>/<agent_id>`) or
`<project>/.plak/workspaces/<tree8>-<agent_id>` (jj). `tree8` is the first eight
hex digits of the tree identity's SHA-256 digest. Closing a
child removes its copy once nothing needs it: at once if it produced nothing,
or after its candidate is adopted. A copy whose candidate was never adopted
stays until you adopt or `discard_workspace` it. Candidate and landing-provenance
pins belong to retained records, independently of the checkout's lifetime.

## What a spawned child sees

- The task text and output schema its parent passed to `spawn_agent`.
- Its **own** template's binding. A child does not inherit its parent's account,
  model, effort or service tier — it gets what its template says, even when the
  template names the same account and model as the parent. A Fast parent may
  spawn Standard children and the reverse.
- Its **own** template's authority. A fresh child's spawn menu is its own
  template's `spawns` list, and it may adopt only when its template sets
  `may_adopt`, so nothing is inherited down the tree.
- A checkout shaped by `workspace` (inherit vs fork) and a capability
  ceiling shaped by its tier, as above.

Tools a model can see, grant-gated: `spawn_agent`, `list_agents`,
`send_agent_message`, `wait_agent`, `interrupt_agent`, `close_agent`,
`submit_result`, `adopt_candidate`, `discard_workspace`.
`spawn_agent`, `wait_agent`, `interrupt_agent` and `close_agent` appear only
with a non-empty spawn menu
and remaining depth; `adopt_candidate` only with `may_adopt`; `submit_result`
on every non-root node. On Grok (SuperGrok OAuth and the xAI API) the await and
the interrupt are Grok's own `get_command_or_subagent_output` and
`kill_command_or_subagent`, which take child ids as well as process ids;
`wait_agent` and `interrupt_agent` are not shown there. Killing a child
interrupts its current turn; it does not close it. On OpenRouter (the pi pack)
the await and the interrupt are pi's `wait` and `stop`, which also take child
ids; a bare `wait` watches every child that has not reported and your own
running processes, and `stop` on a child interrupts it without closing it.

When a child finishes, its parent receives a bounded result notification. It
wakes an idle interactive root only through auto-continue, and a parked parent
as described above; otherwise the next admitted parent turn receives pending
results in its context. Results that do not fit remain available in the tree
inbox. Retries reuse the original batch.

Child startup has a 120-second caller deadline. If creation or acknowledgement
remains uncertain, the tree reports recovery required and retains ownership;
a timeout does not mean the child was cancelled or that spawning it again is
safe. A repeated identical `request_key` identifies the original admitted spawn,
including its candidate inputs, even after its workspace changes.

Reopening reconciles the tree without replaying uncertain work. Under `plakd host`
lost work continues by default with one continuation instruction turn;
`[host] resume_after_loss = "hold"` instead keeps it for your Resume, which
is also the embedded faces' default. A child the lost
`plakd` left parked between turns is marked `interrupted` (owner lost) when the
tree reopens. A child that was mid-turn, or whose own turn ended recovery
required, is recovered rather than stranded: its session is reopened exactly,
the unfinished turn is recorded once as abandoned (never re-sent or re-run), and
the child is marked `interrupted` the same way. Either way its attempt, its
sub-agents and its surviving processes are kept, nothing is retried by itself,
and no result is sent for it; the parent can re-task it with an acknowledged
follow-up or close it, and a crash does not spend the tree's attempt budget. A lost turn
the reopen finds still waiting (at an approval, or admitted but not yet sent)
is closed the same way, never rejoined, and its request is not marked as
something not to act on. Until its recovery has run, a child takes
no turn: mail for it waits and is kept. A child that still reads
`recovery_required` holds none of its parent's child slots, but it does count
toward the tree's node budget until it is closed.

Such a child is settled by reopening its session once more, without replaying
anything it ran. Recovery is plakd's job, not the model's: no agent has a
recovery tool, and `list_agents` says the host is recovering that child only
while recovery is actually in progress. Before a recovery claim is held, the
row says recovery has not started and `close_agent` ends the node. It
runs:

- automatically, in the background, when the tree is reopened;
- when a parent sends `purpose=followup` with `acknowledge_recovery` set to the
  child's current `attempt_id`; this acknowledges that a tool may have changed
  the workspace, settles recovery, and admits a fresh attempt rather than
  replaying uncertain work;
- when you request root recovery;
- when a JSONL client sends `invoke_tool` with `recover_agent` and the child's
  `agent_id`.

Recovery runs in the background and never holds up the session. Each run that
did something posts one note naming the children it recovered and the ones it
could not (with the reason). The one-child retry retries a refusal; a recovery operation
only selects children with unresolved session outcomes. A child whose interrupted
turn may have run a tool gets a warning that its workspace may have changed.
The tool's unobserved conversation result is not kept or replayed; workspace
changes remain in the child's workspace for review, not erased. A child whose
session was never created (the create was refused before it wrote anything)
ends `failed` with kind `spawn_refused`: a follow-up is refused
(`followup_closed`), and the parent closes it and spawns a new agent. A durably
submitted result is preserved as `completed` when only retirement was
uncertain. A fenced child's automatic waiter recycle settles a successful quiet
reopen as an ordinary failure, not another recovery request. A child whose copy
was mid seal or adopt stays `recovery_required` until it is closed.
A refusal to reopen or initially publish settles nothing and says why:
`recovery_lease_held` means
another process still holds the child's session (automatic recovery does not
wait; the one-child retry waits up to 35 seconds), and the others are
`recovery_session_unavailable`, `recovery_storage_unavailable`,
`recovery_effect_evidence_refused` and `recovery_owner_live` (the child is
still being settled by this process). A close or interrupt can time out while
release continues in the background. Its ownership slot clears when release
returns, even on failure, and the tree automatically tries recovery; no relaunch
is needed just because release was slow. When no retry can help (a session an
incompatible build created, or `recovery_effect_evidence_refused`),
`list_agents` names `close_agent` instead, and closing the child records that
refusal as its failure and frees its slot.

A child whose seal or adopt was interrupted has its session settled the same
way, but whether the VCS step landed is not something plakd can tell, so the
child stays `recovery_required`: the one-child retry reports the blocker in
`workspace_recovery` (or refuses `recovery_vcs_ambiguous` when the session was
already settled), `list_agents` names `close_agent` as the remedy, and closing
it after you have inspected the copy ends it and frees its slot.

A failed child turn reports its canonical error class and, when available,
operation phase, HTTP status and provider code before the sanitized failure
message and request-attempt summary. These details help distinguish an unreachable
provider from a provider refusal; they do not authorize retrying completed work.

Recovery reports the state after sealing finishes. A successfully sealed
child is reported as failed and idle, not as a VCS ambiguity. A seal that
actually fails reports `mint_unavailable` with the seal diagnostic and leaves
`seal_failed` on the attempt; inspect its retained copy before closing it.
If the tree store refuses to publish the seal completion, recovery reports
`recovery_storage_unavailable` instead of claiming it succeeded. For a child
already failed and idle in this process, retry that one child (`u`) to retry the
publication: a recovery operation does not select that child. This does not rerun its
seal. If a seal failed in the same drain, the storage refusal includes both
diagnostics. A recorded `seal_failed` diagnostic survives restart and still
names the retained copy's inspect/close remedy; it is not a guess about whether
a seal landed. Only a
genuinely unresolved VCS step is reported as `recovery_vcs_ambiguous`.

## Candidates and adoption

This is the part worth understanding before you turn spawning on.

A child spawned with `workspace=fork` **seals** its result as a *candidate*: a
pinned snapshot of that minted copy's edits, identified by a `candidate_id`
that shows up on the child's row in `list_agents` and in the Agents list.
Inherit children write (if `mutate`) or read on the shared checkout and seal
nothing.

A candidate is not in your checkout. Nothing the child wrote reaches you until
an agent with `may_adopt` calls `adopt_candidate`, which three-way merges the
candidate against your live tree and applies it **as working-tree changes with
no commit**. Your HEAD and your index are untouched; you review a normal
uncommitted diff, exactly as if you had made the edits.

Two things can go wrong, and both are ordinary failed results rather than
corruption:

- **`merge_conflict`** — the merge did not apply. The child's copy is kept, so
  nothing is lost. For an entirely textual conflict, the refusal names a
  pinned conflict candidate. Spawn a resolver with `workspace=fork` and
  `inputs=[conflict_candidate_id]`, then adopt its resolved candidate. Or
  explicitly adopt the conflict candidate with `accept_conflicts=true` to take
  its markers into your own checkout. A resolver with markers still present
  also requires that explicit flag. On jj, the checkout shows markers, and
  jj still records the conflict until it is resolved.
- **`target_changed`** — your tree moved since the adopting agent last looked.
  Re-read and adopt again.

On jj, adoption updates your working-copy tree while preserving the child's
files. On git the child's copy is left untouched and only your working tree is
patched.
Conflict candidates and their resolvers belong to the original adopter's
checkout only. Successful resolution accepts the source once; `adopted_via`
names the conflict or resolver used. Non-textual conflicts keep the plain
refusal listing paths and kinds.

To undo an adoption, call `adopt_candidate` with the same `candidate_id` and
`revert:true`. Both backends remove that landing's delta while preserving later unrelated
edits. A conflicting reversal changes nothing. Revert later adopted candidates
from the same copy first; the refusal names them. The candidate stays available
for re-adoption even after its copy is reclaimed.

Workspace rows carry a status you will see in the Agents inspector: `active`, `adopting`,
`adopted`, `discarding`, `clean_removed`, `discarded`. (`blocked` is an *attempt* status, not
a workspace one.)

Finished children are revivable until their conversation is retired. By default,
sealed dormant conversations are retained for 7 days and up to 128 conversations
(oldest first). Retired children accept no follow-up. Retention never discards
unadopted work: `list_agents` names every retained candidate on its retired row,
and those candidates still work with adoption and spawn inputs.

## Talking to a running child

After its result is delivered, a finished child is dormant: it no longer uses
the active-child or tree cap and remains revivable with follow-up mail.
plakd automatically reclaims covered dormant git checkouts after ten minutes
or when fork checkouts exceed the default 4 GiB soft budget. It seals work and
keeps candidate refs first, and restores the same checkout on follow-up.
Unknown ignored files, secrets, independent staged versions, shared/live
copies and uncertain coverage (including JJ) retain the checkout instead.
Home-scoped `orchestration.workspace_idle_seconds` and
`orchestration.workspace_budget_mib` configure these triggers.

- **Follow-up** — `send_agent_message` with `purpose = "followup"` re-tasks a
  finished child on a new attempt, optionally with a new output schema. This is
  how a parent iterates on a child's result instead of spawning a fresh one.
  When only the provider configuration or compiled presentation changed, and
  the account, model and template are the same, that follow-up recompiles the
  configuration at the child's quiescent checkpoint and continues. It is not
  failover. If the account, model, template or authority changed, or the
  recompile is refused, the follow-up fails as `followup_binding_changed` and
  the child stays settled: spawn a new child from the template.
  A live-fork copy first catches up with its parent's current state when the
  merge is clean; `refresh:false` keeps its old base. Copies minted over a
  candidate, including reviewers and resolvers, never catch up automatically.
  Conflicts keep the old copy and base, and report paths to both agents.
- **Interrupt** — `interrupt_agent` cancels that child's current turn only. Any
  open `wait_agent` returns `interrupted`, the node stays listable, and it can
  still take follow-up mail. There is no separate resume tool.
- **Operator interrupt** -- interrupting the root's turn also interrupts every
  child that is running, so nothing keeps spending behind your back. They stay
  listable and resume on mail; nothing is closed.
- **Close** — `close_agent` ends the child and its descendants permanently.
  Closed rows and any already submitted output stay inspectable in `list_agents`.
  If cleanup needs recovery, the node stays `recovery_required` even if its
  pending seal succeeds or fails. Recovery preserves the close and does not
  send you a new result from that child.

Clients invoke the typed interrupt, close and stop-all operations. Confirmation
and presentation belong to the client; the host retains cancellation and
retirement authority.

Interrupt and close return once the request is saved and cancellation is
dispatched. Session release finishes in the background; the child cannot take
new work while it is still releasing. A cleanup failure remains visible as
`recovery_required`, rather than making the screen wait for the release deadline.
The initial answer always acknowledges the saved intent once cancellation is
dispatched, even when release fails immediately. A retirement failure then adds
one tree notice; it does not change that initial answer. Headless exit also joins
the background job cleanup and operation receipt within its shutdown allowance.
If dispatch cannot be confirmed within five seconds, the tool still acknowledges
the saved intent while cancellation and release remain owned in the background;
that answer does not claim the child has stopped.

## git and jj

Release tarballs and default source builds use Git copies. In a colocated
repository (`.jj` and `.git`), a Git-only build reports this choice in
`plakd doctor` and once in a new session. A JJ-only repository is refused with
`this build has no jj support; use a build with the jj feature`.

Enable `plakd/jj` for native JJ support (included in maintainer builds). When
enabled, `.jj` takes precedence over `.git`. Workspace operations use `jj-lib`
in process and do not require the `jj` executable. See
[custom builds](getting-started.md#build).

- An operation that leaves the checkout tree unchanged need not stale the
  copy. If the repository has divergent operation heads or a rewrite stales
  the copy, plakd returns `workspace_recovery_required` and preserves modified
  and untracked files. Inspect and integrate the operations with JJ; plakd does
  not reconcile or reset the checkout automatically.
- Dirty checks do not snapshot your files. A checkout that cannot be proved
  clean—for example, a sparse checkout or one with unexplained files—may be
  shown as dirty.
- Do not run `jj git init` inside a plakd-minted copy: that creates a separate
  repository instead of a workspace of the launch repository.
- Native operations support JJ CLI minors 0.45 through 0.47 (library 0.47.1).
  Human JJ commands remain usable; immutable candidate pins do not create JJ bookmarks
  or tags that change normal rewrite rules.

For JJ users, the recommended repository configuration is:

```toml
[revset-aliases]
"immutable_heads()" = "builtin_immutable_heads() | (working_copies() ~ @)"
```

plakd never writes this owner setting. It protects running forks' ancestry from
owner rewrites. Ordinary parent edits, `jj describe`, `jj commit` and `jj new`
do not stale a running fork. In child copies, use `jj st`, `jj diff`, `jj log`
and `jj commit`, not Git; repository-wide operations and protected configuration
changes are refused. Inspect `plakd doctor`'s `jj_cli` row for CLI version skew.
Close or discard dormant JJ copies explicitly; JJ reclamation is not yet available.

## `plakd agent`: driving plakd as JSONL

Each input frame may contain at most 1 MiB, counting its newline. An oversized
frame disconnects the host after bounded cleanup; it is not drained for
recovery. This includes extra fields and tool arguments. Decoded prompt text
has a separate 64 KiB limit, and command ids have a 256-byte UTF-8 limit.
Malformed JSON and ordinary command errors remain recoverable diagnostics.


`plakd agent` attaches the hosted session loop over newline-delimited
JSON (`v=1`) on stdin and stdout. Every object carries `v` and `kind`; a
command may also carry an `id` that the host echoes on its replies. Stdout is
machine-only; diagnostics go to stderr. Flags match `plakd run`.

```
$ plakd agent --account grok --model grok-4.6 --effort low
< {"v":1,"kind":"prompt","id":"1","text":"list the crates in this workspace"}
> {"v":1,"kind":"hello",...}
> {"v":1,"kind":"ready",...}
> {"v":1,"kind":"busy",...}
> {"v":1,"kind":"tool","state":"running",...}
> {"v":1,"kind":"tool","state":"done","duration_ms":812,...}
> {"v":1,"kind":"assistant","text":"..."}
> {"v":1,"kind":"assistant_done",...}
> {"v":1,"kind":"turn",...}
< {"v":1,"kind":"tree","id":"2"}
> {"v":1,"kind":"tree",...}
< {"v":1,"kind":"quit","id":"3"}
> {"v":1,"kind":"bye",...}
```

Commands you can send: `prompt`, `interrupt`, `background`, `compact`,
`recover`, `resume`, `resume_queue`, `resolve_approval`, `tree`, `interrupt_node`,
`close_node`, `stop_all`, `stop_processes`, `clear`, `invoke_tool`, `fork`, `quit`.

Events you will commonly receive: `hello`, `ready`, `status`, `busy`,
`assistant`, `assistant_done`, `tool`, `error`, `turn`, `tree`, `queue`, `bye`.
The complete event table is in [the product spec](../spec/02-plak-product.md)
§4.3.

Every tool the host announces is terminalised: a `running` line, then exactly
one `done` / `failed` / `cancelled` / `rejected` line for the same `call_id`,
carrying `duration_ms` when the host could stamp the call's wall time.

`invoke_tool` is an idle-only host injection of the same grant-compiled
executor the model uses, with an optional `agent_id` to target a node. During a
turn, models still call the topology tools themselves. `fork` explicitly
branches the session.

To attach to an existing session, `plakd agent --session <uuid>`; its recorded
binding wins over any flags.

## Trying it

`docs/reference-config/` documents every key inline.
`bin/plakd/presets/` pins the same four roles to one account each, and
`tests/fixtures/config-scenarios/` has single-agent, mixed-account tree, direct and PTC variants. Copy a scenario's
`config.toml` and its `agents/*.toml` into the directory `plakd config show`
reports on its first line, log in to the accounts it names, and start a session.
Nothing there is loaded automatically.

### Your first tree

Use the annotated reference home, in a throwaway `PLAK_HOME` so nothing you
already have is disturbed. Give it an absolute path without operator-placed
symlink ancestors. plakd accepts macOS system aliases such as `/tmp` and `/var`;
using a directory directly under your home keeps the example portable.

```sh
export PLAK_HOME="$HOME/plak-tree-demo"
mkdir -p "$PLAK_HOME" && cp -r docs/reference-config/. "$PLAK_HOME/"
plakd config show | head -1      # confirms which home you are on
```

That home is already a tree: `[root] agent = "root-agent"` names
`agents/root-agent.toml`, and `[roster] working_set = ["worker", "reviewer",
"researcher"]` names the three templates the root may hand work to. All
three are leaves; to let the worker hand research on, add
`spawns = ["researcher"]` to `agents/worker.toml` and raise
`[orchestration] max_depth` to 2. Edit `account` and `model` in each of the four
files to accounts you are actually logged in to (`plakd status`), then:

```sh
cd ~/your-project     # a git or jj checkout; the tree needs one
plakd agent
```

Send a JSONL prompt asking the root to delegate (or use your wire client).
The request must ask for work to be handed off:

> Have the worker, with workspace=fork, add a `NOTES.md` with three
> bullet points about this repository, then have the reviewer read it, then
> adopt the result.

Request the tree view while it runs. The root and `worker` child expose tier
and workspace facts. When the forked child seals, its row gains a
`candidate_id`. Nothing has reached your checkout yet.

When the root calls `adopt_candidate`, the child's edits land in your working
tree as **uncommitted changes**: `git status` shows `NOTES.md` as a new file,
`git log` has not moved, and any edit you had in flight is still there. Review
it exactly as you would review your own diff.

If nothing appears, the usual causes are an empty working set, a working-set
template with no `description`, or `[orchestration] subagents` turned off.

Transient child failures can continue automatically on the same assignment
(default one continuation; `orchestration.transient_resumes = 0` disables it).
A network wait is shown as `network`; interrupt or close cancels it. Pending
child continuation survives session reopen and host restart. When continuation is exhausted, a
failed fork still exposes its ordinary partial candidate for explicit adoption,
or you can follow up on the same child copy.
