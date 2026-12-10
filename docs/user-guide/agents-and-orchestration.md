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
- `working_set`: the templates the root may spawn, in the order the model sees
  them. Every one needs a non-empty `description`, which is the card the
  spawning model reads.
- `root_composition`: an optional override of the root's composition.

When a session is created, Home freezes the root and every template reachable
from it (the working set, and each template's `spawns` list) at the current
settings revision. Later pushes do not change a running tree.

```json
"default_profile": { "root": "lead", "working_set": ["worker", "reviewer"], "root_composition": null }
```

A child's own spawn menu is its template's `spawns` list. An empty `spawns`
list makes a leaf.

## Placement

A session is created on a paired runner with an absolute workspace under one
of that runner's roots (wire `new_session` with a `request_id`, a `runner`
object naming the runner and its paired machine ID, a `workspace` and an
optional `profile`). If the root template sets `runner`, it must be that
runner. Every agent in the tree runs its `shell` tool on the same runner and
in the same workspace as the root.

## Tiers

`spawn_agent` takes a `tier`, clipped down to the template's `max_tier`:

| Tier | Meaning |
| --- | --- |
| `read_only` | Plak file writes refused. |
| `execute` | Process tools allowed; Plak file writes refused. |
| `mutate` | File writes allowed. |

By default a child shares its parent's workspace at its clipped tier, `mutate`
included. `workspace: "fork"` gives it its own copy of the parent's checkout
instead, minted on the same runner; the child's edits stay in that copy until
its parent adopts them. `spawn_agent` offers no `runner` or `inputs` field, and
a spawn whose template sets `runner` or `requires_native_mint` is refused with
`mint_unavailable`, because copies cannot move between runners yet. Tiers
are not a sandbox: a shell can still do anything the runner's user can.

## The topology tools

A line is granted some of these tools:

| Tool | Granted when |
| --- | --- |
| `spawn_agent` | The caller may spawn, depth remains, and its spawn menu is not empty. |
| `send_agent_message`, `list_agents` | The caller may spawn or has message peers. |
| `wait_agent`, `interrupt_agent`, `close_agent` | The caller may spawn and depth remains. |
| `submit_result` | Every non-root agent. |
| `adopt_candidate` | The caller's template sets `may_adopt` (always for the root). |
| `discard_workspace` | The caller may spawn. |

`spawn_agent` requires `template`, `prompt`, `output_schema_json` and `tier`,
and takes an optional `description`, `workspace` and `request_key`. A repeated
`request_key` with the same brief returns the same child instead of a second
one; the same key on a different brief is refused. `output_schema_json` is the
JSON schema of the child's `submit_result` object.

A tree is at most 4 levels deep, and one agent has at most 64 live direct
children. The tree has its own node and attempt budgets; a spawn past them is
refused with `spawn_budget`.

Each topology call is keyed by its turn and provider call ID and answered from
the tree's receipt, so a retried call never spawns twice. A parked
`wait_agent` keeps its line in memory until the tree answers it.

Mail a child sends its parent reaches the root without a `wait_agent`: the
root's next turn appends its unread messages to the prompt, up to the prompt
size limit. A steer carries none. The mail stays unread until the root's line
accepts that turn, so a withdrawn or refused turn leaves it for the next one.

## Forked children

When a forked child's attempt ends, the tree seals its copy into a candidate
and its result mail names it (`"candidate": "cand-..."`). A child that changed
nothing seals to no candidate. `adopt_candidate` lands a candidate from the
caller's subtree on the caller's own checkout as uncommitted changes and lists
the changed files. If the candidate conflicts with the checkout, the call
returns `outcome: "refused"` with `merge_conflict` and the conflicting paths,
and changes nothing: the checkout and the child's copy stay as they were.
`revert` and `accept_conflicts` are not available on a hosted tree.
`discard_workspace` removes a child's copy (`ws-<agent>`) and drops its
unadopted candidates.

Adopt and discard calls wait until the runner answers. If the runner restarts
while an adopt is in flight and cannot say whether it landed, the call returns
`outcome: "recovery_required"`: inspect your checkout before adopting from that
copy again. A copy left idle for the profile's `workspace_idle_seconds` is
removed once its work is sealed; its candidates stay adoptable.

## What a child sees

- The prompt and output schema its parent passed.
- Its own template's binding: account, model, effort and tier. A child does
  not inherit its parent's model.
- Its own template's spawn menu.
- No session history tools: `sessions_list`, `sessions_search`,
  `sessions_read` and `sessions_query` are offered to root lines only.

A child that fails with `refused` keeps the provider's content-policy message.
Start a fresh child with a handoff of the completed work rather than mailing
the failed one.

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
