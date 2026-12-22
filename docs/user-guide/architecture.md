# Architecture

Plak is the Plakous single-agent library run durably across three machines
that trust each other as little as possible: a host that coordinates, a
gateway that holds credentials and runners that execute. This page connects
the [README](../../README.md) to the normative [specification](../spec/README.md):
read it to find which crate owns a behavior, how a turn travels, and which
customization mechanism to reach for first. The spec sections linked here
are the authority when this page and the code disagree.

## Two layers: the library and the product

Plakous (L0) is exactly four crates. It owns the agent loop, providers,
tools, admission, persistence and recovery, and it knows nothing about the
host, the gateway or runners. The product crates compose it; they never call
providers directly or run a second inference loop.

| Layer | Crate | Owns |
| --- | --- | --- |
| L0 | `plakous-model` | Provider-neutral model contracts: `LanguageModel`, descriptors, tool definitions |
| L0 | `plakous-tools` | Portable tool contracts, registries, exposure maps and the `ToolPack` seam |
| L0 | `plakous-agent` | The single-agent runtime: one-owner driver, history, checkpoints, compaction |
| L0 | `plakous` | The facade: session workflows and backends, coding/MCP/web packs, prompts, profiles |
| Below the facade | `plakous-providers` | Three wire codecs, the route registry, dispatch, transport and exact-route auth |
| Below the facade | `plakous-runner`, `plakous-image` | Runner wire protocol; image sniffing and normalization |
| Product | `plakd-wire-types` | Wire protocol 14 DTOs shared by host and clients |
| Product | `plakd-core` | Hosted actors (`Home`, `Tree`, `Line`), the agent tree and its store |
| Product | `plakd-gateway`, `plakd-runner`, `plakd-accounts` | Gateway service, runner machine, account identity and secret files |
| Product | `plak-client` | Client side of the wire: host config, credentials, session API |
| Binaries | `plak`, `plak-host`, `plak-gateway`, `plak-runner` | Thin command lines over the crates above |
| Deploy | `plakd-native` | Native Linux and macOS shell for `plakd-core` under [`plak-host`](self-hosting.md) |
| Deploy | `plakd-cloudflare` | Worker entry points binding `plakd-core` to platform events |

Embedders depend only on `plakous`. The product crates are repository-only
and offer no supported Rust API. The full map, with directories and allowed
edges, is [spec 00](../spec/00-overview.md#crate-map).

## Three trust zones

Each zone holds one kind of authority: no machine holds both a provider
credential and a shell. The host can use both through scoped keys, but it
never holds the credentials or runs the commands itself.

```text
  clients ──wire 14──▶ plakd-core (Cloudflare Workers/DO, workerd or native plak-host)
                        │  Home · Tree · Line
                        │  no provider credential, no shell
             caller key │                   │ pinned edge key
                        ▼                   ▼
            plak-gateway                  plak-runner (each machine)
            provider logins, API keys,    shell, files, git, jj;
            MCP bearers; no shell         no model credential
```

- **The host** holds settings, session state and two keys: a gateway caller
  key scoped to the accounts it may relay, and the runner edge private key.
  Home admits only user principals listed in settings. Cloudflare uses
  Access, local `workerd` uses separate browser and owner tokens, and the
  native host uses named device tokens and user-only web cookies.
- **The gateway** keeps subscription logins and API keys as `0600` files,
  relays model calls, journals responses, audits callers and has a kill
  switch (`plak-gateway disable`). It has no TLS: keep it on loopback, a
  tailnet or the private Workers VPC binding.
- **A runner** dials out to the relay, so it needs no listener. It admits
  only home IDs on its allowlist (`plak-runner allow`) and checks each
  host's pinned edge key; the relay carries only ciphertext. Its workspace
  roots limit which directories a host may name; they do not contain what a
  command can reach.

Nothing in any zone sandboxes the shell. The
[security model](known-limits-and-security-model.md) and
[spec 04](../spec/04-security-and-boundaries.md) state exactly what is and
is not protected.

## How a turn travels

1. A client sends a prompt intent on the authenticated `/wire` WebSocket.
   **Home** checks the principal and routes it to the session's **Tree**.
2. The Tree records the command and delivers it to the root agent's
   **Line** through a receipted outbox, so a restart neither loses nor
   duplicates it.
3. The Line builds its agent from the settings revision the tree froze at
   creation, so a later settings push affects new sessions only.
4. Each model round goes through the gateway. After a reset the Line
   reattaches to the gateway's response journal; a round that may have been
   sent is never sent again.
5. Each tool call on a runner is journaled in the Line before it is sent and
   keyed so a replay returns the runner's retained outcome, never a second
   run. A call interrupted by a reset settles as an unknown outcome.
6. The turn settles on exactly one terminal fact. The Line sends committed
   facts to the Tree, which projects transcript rows; live text streams to
   Home and out to attached clients.

Child agents are more Lines in the same Tree, created by the orchestration
tools (`spawn_agent`, `wait_agents`, `message_agent`, `list_agents`,
`apply_agent_changes`, `stop_agent`, and `submit_result` for a child with an
output schema). See [Agents and orchestration](agents-and-orchestration.md)
and [spec 02 §4](../spec/02-plak-product.md#4-sessions-and-the-host).

## What the model sees: Direct, Code Mode and deferred tools

A template's `composition` decides how tools are presented, and a line keeps
the composition it first resolved for its life.

| Presentation | The model sees | How it calls the rest |
| --- | --- | --- |
| `direct` | The six coding tools (read-only nodes omit `edit` and `write`), granted orchestration tools and eager optional tools | `tool_search` and `tool_call`, presented only when something is deferred |
| `code-mode-js`, `code-mode-py` | Only `exec` and `wait` | A JavaScript (`djs`) cell calls `tools.read`, `tools.bash`, `tools.search` and `tools.call`; a Python (`micro-monty`) cell calls eager tools as bare async functions (`await read(...)`, `await bash(...)`) and reaches deferred tools through `tools.search` / `tools.call` |
| `plakous-default` | `code-mode-js` for a model enrolled for Code Mode, `direct` for every other model | As above |

Optional packs (`sessions`, `web`, `image`, `amp`) and every MCP server are
**deferred by default**: the first prompt carries one inventory line with
each namespace and its count, and the tools stay out of the catalog until
the model searches. Set `"exposure": "eager"` on an MCP server, or set a
per-pack map under `line_tools.templates.<name>.exposure` (for example
`{ "web": "eager" }`), to present them up front. Deferral keeps the prompt
prefix stable, so provider prompt caches keep hitting.

Code Mode cells run in process with bounded memory, fuel and recursion. A
cell waiting on a tool call can be suspended to bytes and resumed later, so
it survives Durable Object hibernation. Cells give no OS isolation from
their host process.

Before it pays for compaction, the library tries **Stage-1 observation
masking**: at the occupancy trigger it replaces older large tool results
with placeholders that name the call ID, at no model cost. Paid compaction
runs only when masking cannot make enough room.
[Spec 01 §10](../spec/01-plakous-library.md#10-compaction) and
[spec 02 §6](../spec/02-plak-product.md#6-what-the-model-sees) own the
details.

## Choose the simplest customization

Start at the top and move down only when the step above cannot express what
you need.

1. **Settings and profiles.** Templates choose the account, model, effort,
   composition, tier and optional tools; profiles choose the root and what
   it may spawn. See [Configuration](configuration.md).
2. **Workspace instructions and skills.** Put project rules in `AGENTS.md`
   and reusable procedures in `.agents/skills/<name>/SKILL.md` in the
   workspace. A line enrolls them from its runner when it is first
   configured.
3. **MCP servers.** Add Streamable HTTP servers per template with
   `line_tools`; keep their bearers in the gateway with `"gateway": true`.
4. **Code Mode.** Switch a template to `code-mode-js` or `code-mode-py` when
   the model should compose many tool calls in code instead of one call per
   round.
5. **A client of your own.** Speak wire protocol 14 to present sessions your
   way; see [Integrating](integrating.md). The host keeps every authority
   decision.
6. **Rust embedding.** Build on the `plakous` facade when you need your own
   tools, model adapter, storage or process. See [Embedding](embedding.md).

## Where to read next

| Question | Read |
| --- | --- |
| Loop, sessions, providers, tools, compaction | [Spec 01](../spec/01-plakous-library.md) |
| Host, wire, gateway, prompts, credentials | [Spec 02](../spec/02-plak-product.md) |
| Agent tree, workspaces, topology tools | [Spec 03](../spec/03-orchestration.md) |
| Trust, credentials, redaction | [Spec 04](../spec/04-security-and-boundaries.md) |
| Gates, tests and evidence | [Spec 05](../spec/05-testing-and-evidence.md) |
| Platforms, features, build and release | [Spec 06](../spec/06-build-and-support-surface.md) |
| Every configuration key | [Spec 07](../spec/07-config-reference.md) |
