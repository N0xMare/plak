# Agents and orchestration

A hosted session is an agent tree. It starts with one root agent. If the
settings give the root a working set, the root can spawn child agents, mail
them, wait for their results and close them. The Tree object owns the
topology; each agent runs in its own Line object. The normative rules are in
[spec 03](../spec/03-orchestration.md).

## Templates and profiles

Agents are built from the templates in the
[settings document](configuration.md#templates). A template names an account
kind, an exact model and its options; it never names a credential.

A new session selects a profile: the document's `default_profile`, or one
entry of `profiles` by exact name. The profile names:

- `root`: the root template. A session without one is refused.
- `working_set`: up to five distinct templates the root may spawn, shown
  sorted by name. Each needs a non-empty `description`, which is the card the
  spawning model reads.
- `root_composition`: an optional override of the root's composition.

When a session is created, Home freezes the root and every template reachable
from it (the working set, and each template's `spawns` list) at the current
settings revision. Later pushes do not change a running tree.

```json
"default_profile": { "root": "lead", "working_set": ["reviewer", "worker"], "root_composition": null }
```

A child's menu preserves its template's `spawns` order, omitting the child
itself. An empty menu makes a leaf.

## Placement

A session is created on a paired runner with an absolute workspace under one
of that runner's roots (wire `new_session` with a `request_id`, a `runner`
object naming the runner and its paired machine ID, a `workspace` and an
optional `profile`). If the root template sets `runner`, it must be that
runner. By default every agent in the tree runs its `bash` and file tools on
the same runner as the root.

## Tiers

`spawn_agent` takes an optional `tier`, which defaults to the template's
`max_tier` and is clipped down to it:

| Tier | Meaning |
| --- | --- |
| `read_only` | Process tools allowed; Plak file writes refused. |
| `mutate` | File writes allowed. |

Settings that still say the retired `execute` are refused. Tiers are not a
sandbox: a shell can still do anything the runner's user can.

## Workspaces and machines

By default a child shares its parent's checkout at its clipped tier, `mutate`
included. `workspace: "fork"` gives it its own copy of the parent's checkout
instead, minted on the session's runner; the child's edits stay in that copy
until its parent adopts them.

`machine` places a child on another paired runner, such as `"mac"`, and then
`workspace_path` must name an absolute directory on that runner. The child
works in that directory directly. A fork cannot move between runners, so
`workspace: "fork"` together with `machine` or `workspace_path` is refused
with `cross_runner_copy_unavailable`; a machine without a path is refused with
`runner_mismatch`, and an unpaired name with `runner_not_configured`.
`machine: "local"` means the caller's own runner. `list_agents` and the
client's tree view show each child's machine and workspace path. A spawn whose
template sets `runner` or `requires_native_mint` is refused with
`mint_unavailable`.

## The topology tools

A line is granted some of these tools:

| Tool | Granted when |
| --- | --- |
| `spawn_agent` | The caller may spawn, depth remains, and its spawn menu is not empty. |
| `message_agent`, `list_agents` | The caller may spawn or has message peers. |
| `wait_agents`, `stop_agent` | The caller may spawn and depth remains. |
| `apply_agent_changes` | The caller may spawn; `adopt` also needs the template's `may_adopt` (always for the root). |
| `submit_result` | A child whose parent passed an `output_schema`. |
| `list_machines` | Always, in sessions created since the tool exists. |

`spawn_agent` requires `template` and `prompt`, and takes an optional
`description`, `tier`, `workspace`, `machine`, `workspace_path`,
`output_schema` and `request_key`. A repeated `request_key` with the same
brief returns the same child instead of a second one; the same key on a
different brief is refused.

A child's result is its final message. Only when the parent passes
`output_schema`, a JSON object schema, is the child offered `submit_result`,
whose arguments are the result object; an invalid object is refused with
`schema_mismatch`. A child that finishes while children of its own still run
closes them, and its result stands.

`message_agent` picks the delivery itself: a parent's message steers its
running child, re-tasks its idle finished, interrupted or recovery-required
child on a new attempt, and otherwise waits in the recipient's inbox. A child
whose line stopped cannot run again: the message is refused with the reason. `stop_agent` interrupts a child's turn
(`mode: "interrupt"`, the default) or closes it (`mode: "close"`);
`discard_workspace: true` on a close also discards a forked child's copy.
`list_agents` returns one page of at most 100 rows under a fixed byte cap,
active agents first; closed agents appear only with `include_closed: true`,
and `next_offset` reads the next page.

`list_machines` shows each paired machine's state, with its reason, and its
free CPU, memory and GPU memory, so an agent can check before it starts heavy
work or picks a `machine`. It reserves nothing: two agents can still choose the
same machine at once.

A tree is at most 4 levels deep, and one agent has at most 64 live direct
children. The tree has its own node and attempt budgets; a spawn past them is
refused with `spawn_budget`.

Each topology call is keyed by its turn and provider call ID and answered from
the tree's receipt, so a retried call never spawns twice. A parked
`wait_agents` keeps its line in memory until the tree answers it.

Mail a child sends its parent reaches the root without a `wait_agents`: the
root's next turn appends its unread messages to the prompt, up to the prompt
size limit. A steer carries none. The mail stays unread until the root's line
accepts that turn, so a withdrawn or refused turn leaves it for the next one.

## Forked children

When a forked child's attempt ends, the tree seals its copy into a candidate
and its result mail names it (`"candidate": "cand-..."`). A child that changed
nothing seals to no candidate, and then there is nothing to adopt: work from an
earlier attempt is never landed in its place. `apply_agent_changes` with
`action: "adopt"` lands the candidate of the child's latest sealed attempt on
the caller's own checkout as uncommitted changes and lists the changed files. If the candidate conflicts with the checkout, the call
returns `outcome: "refused"` with `merge_conflict` and the conflicting paths,
and changes nothing: the checkout and the child's copy stay as they were.
`action: "discard"` removes a child's copy (`ws-<agent>`) and drops its
unadopted candidates.

Adopt and discard calls wait until the runner answers. If the runner restarts
while an adopt is in flight and cannot say whether it landed, the call returns
`outcome: "recovery_required"`: inspect your checkout before adopting from that
copy again. Session creation freezes `orchestration.workspace_idle_seconds`.
After that much idle time, the host has the runner remove a forked copy once
its work is sealed. Its candidates stay adoptable.

## What a child sees

- The prompt its parent passed, and the result schema when there is one.
- Where it works: its parent's checkout, its own fork, or a directory on a
  named machine.
- Its own template's binding: account, model, effort and tier. A child does
  not inherit its parent's model.
- Its own template's spawn menu.
- No session history tools: `sessions_list`, `sessions_search`,
  `sessions_read` and `sessions_query` are offered to root lines only.

A failed child's result names its failure kind and why it failed; one the
provider refused under its usage policy fails with `provider_policy`. Change
the task before re-tasking it, or start a fresh child with a handoff of the
completed work.

## Seeded forks

A tree can start a line from another line's history. The new line installs
the source line's exported history only if its seed commitment matches the
recorded digest; otherwise it settles as `seed_refused` and the tree holds the
node for recovery.

Forking an idle session starts a new session this way from the root's
current head, on the same runner, workspace, settings revision and frozen
profile. The two sessions share nothing afterwards: a turn on either never
reaches the other's history.

## Clients and the tree

A client attached to a session sees the tree through wire intents: open the
topology navigator, mail a node, interrupt or close a node, and stop the whole
tree. See [Integrating](integrating.md).

Any number of clients can have the same child's transcript open, and each can
write to it. A running child reads the message at its next step; a finished one
starts a new turn with it. The agent that spawned the child reads a short
notice of what you wrote, which starts no turn.
