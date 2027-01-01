# Configuration reference

The tables below pin the bounded keys. A hosted home reads its settings
document through `crates/hosting/plakd-wire-types/src/hosted_settings.rs`, which owns its whole grammar. Usage belongs in the [configuration guide](../user-guide/configuration.md).

## 1. Files and discovery

`PLAK_HOME` must be absolute when set; otherwise use `$HOME/.plak`. The
gateway reads `<home>/gateway.toml` and the runner
`<home>/runner/runner.toml`; credentials stay in the gateway's home
(chapter 02 §2.3). No file overlays from a project directory. The `plak`
client reads `$PLAK_CONFIG`, else `$XDG_CONFIG_HOME/plak/config.toml`, else
`~/.config/plak/config.toml`. A program that changes this file reads,
checks and replaces it under the lock file beside it. A hosted home's
settings live only in its settings document.

`plak-host` reads `<home>/host/host.toml` unless `--config` selects another
file. The closed grammar, bounds and defaults belong to
`crates/hosting/plakd-native/src/config.rs`. State and configuration
paths are absolute, the listener binds a specific address, and `web_origin`
names the canonical HTTPS origin or explicit loopback HTTP origin. Optional
`runners_file` sets the `0600` dynamic runner store path (default
`<state_dir>/runners.toml`); it is merged with static `[runners.*]` entries in
`host.toml`, with static entries taking precedence. Gateway, runner and
authentication secrets are file references, never inline values. Deployment
settings do not replace Home's settings or prove runner pins.

A template names a provider kind, never a named account. The session's
exact account of that kind (`vertical[/name]`) selects the credential and
budget, never a sibling slot. See chapter 02 §§2, 4.6 for homes and host
lifecycle, and chapter 04 §2.9 for runner authority.

Runner auto-start clears the environment and passes only `PATH`, `HOME` and
the selected `PLAK_HOME` (`crates/hosting/plakd-runner/src/machine.rs`). It
never forwards API-key or proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`,
`NO_PROXY`, `ALL_PROXY`, including lowercase), which can carry credentials.

## 2. Grammar

The settings document is JSON; `host.toml`, `runner.toml`, `gateway.toml` and the client
`config.toml` are TOML. Each accepts only its closed keys, types and choices.
Duplicate, unknown, mistyped or invalid input refuses, never a lenient
fallback. A TOML file's refusal names the file and location; a refused
settings push answers `400` with its reason (chapter 02 §3.1). Removing an optional key or
an optional file restores its defaults. Bare `xai` is not an account; use
the explicit subscription or API vertical.

## 3. The settings document

This section pins the bounded keys of the hosted settings document.
`<profile>` is `default_profile` or `profiles.<name>`.

The `openai_compat` table binds one account, `openai-compat`, with no named
variants or discovery. The endpoint allows plain HTTP only to a numeric
loopback or private address literal (chapter 04 §2.7); use publicly trusted
HTTPS otherwise. The table carries no secret reference; the home's gateway
names the same base URL under `[openai_compat]` in `gateway.toml` and holds
the optional bearer as its `openai-compat` API key. The bearer is
gateway-held on the exact POST pin; changing the URL requires a gateway
restart and never retargets saved sessions.

A hosted settings document carries `api.full_window` and the
`orchestration` keys `max_depth`, `max_children`, `max_nodes`,
`workspace_idle_seconds` and `workspace_budget_mib` with the bounds and
defaults below; Home refuses a value outside its range, and a
new hosted session freezes them into its epoch, except
`workspace_budget_mib`, which nothing reads until the runner reports
checkout sizes. Each is optional, and a document at its defaults reads back
without it. The document's optional `line_tools` table replaces the
deployment's `LINE_TOOLS` (chapter 02 §4.8) for that home.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `openai_compat.base_url` | string | `(required in the table)` | HTTPS, or HTTP to a loopback or private address literal | Base URL; the route appends /chat/completions. |
| `openai_compat.context_window` | integer | `(required in the table)` | positive tokens, greater than max_output_tokens | Operator-declared context window for model literals on this endpoint. |
| `openai_compat.max_output_tokens` | integer | `4096` | 1..=4294967295 | Reserve and request at most this many completion tokens. |
| `openai_compat.reasoning_field` | bool | `false` | true or false | Read visible reasoning fields without requesting a reasoning effort. |
| `openai_compat.strict_tool_schemas` | bool | `false` | true or false | Emit the optional strict field for tool functions. |
| `<profile>.root_composition` | enum or null | `null` | direct\|plakous-default\|code-mode-js\|code-mode-py | Root-only composition override; a session request that names its own root template does not apply it. Children keep their own template composition. |
| `<profile>.root` | string or null | `null` | names a `templates` entry | Template a new session binds at genesis; a session that names neither this nor its own template refuses. |
| `<profile>.working_set` | array of string | `(required)` | 0..=5 names, no duplicates, each a template with a non-blank description | Templates the root may spawn this epoch; every other node spawns from its own template's spawns list. |
| `subagents` | bool | `(required)` | true or false | Selects the delegation variant of the line prompt profile. |
| `orchestration.max_depth` | integer | `1` | 1..=4 | Deepest node the tree admits, counting the root as depth 0. |
| `orchestration.max_children` | integer | `8` | 1..=64 | Unsettled direct children of one node; a settled child frees its slot. |
| `orchestration.max_nodes` | integer | `32` | 1..=65 | Unsettled nodes, the root included. |
| `orchestration.workspace_idle_seconds` | integer | `600` | 1..=65535 | Idle seconds before an idle fork whose work is covered is reclaimed. |
| `orchestration.workspace_budget_mib` | integer | `4096` | 1..=65535 | Soft fork-checkout disk budget in MiB. Home keeps it; no session reads it until the runner reports checkout sizes. |
| `max_model_rounds` | integer | `(required)` | 1..=1024 | Model rounds one turn may run; the next round must answer without tools. A turn has no wall clock, so this is what stops a runaway turn. A line keeps the value of the settings revision its tree pinned. |
| `api.full_window` | bool | `false` | true or false | Admit direct API sessions (openai, anthropic, xai-api) under the model's full input window instead of the provider's price threshold. |
| `compaction_enabled` | bool | `(required)` | true or false | Automatic transcript compaction when a line approaches its context bound. |
| `compaction_trigger_percent` | integer or null | `null` | 1..=100; null uses the route default | Lower the scheduled compaction trigger as a percent of the context window, within safe input bounds. A template override wins. |

OpenRouter uses its discovered context less reserved output and eligible
endpoint limits, not the direct API full-window switch or an implicit cost
cap.

### 3.1 Bounds are closed ranges

Bounds are closed; admission names and refuses out-of-range values rather
than clamp. Snapshot finalization clamps already-resolved tree inputs for
defense in depth. Changing a ceiling requires a code and spec change.
Per-account concurrency is the gateway's `max_inflight_per_account`,
launch-bound and not epoch identity. The attempt cap uses the default in
`crates/hosting/plakd-core/src/orchestration/epoch.rs`, not config; unknown
keys refuse.

Process foreground and runtime budgets are library defaults, not config
(chapter 01 §8.5).

### 3.2 A turn has no wall clock

There is no root-turn deadline. A turn ends at the answer, interruption or
bounded-operation failure. Model and tool operations keep their own bounds.
The model-round cap ends runaway work with a visible note and one tool-free
wrap-up round (chapter 01 §3.3). Children inherit their parent's cap; admitted
turns keep theirs across attachment and restart.

Hosted construction and rebind derive a fixed, window-relative observation cap,
not a config key; each round uses the smaller of that cap and remaining
headroom (chapter 01 observation policy). Large process pages preserve the
private job output path even when clipped or withheld; untruncated small
foreground commands need no output file.

### 3.4 Tool policy

The settings document's `tools` policy holds the tool options:
`web_search_max_uses` (1..=20), `web_search_allowed_domains` or
`web_search_blocked_domains` (at most one nonempty) and
`x_search_allowed_handles`. Only a template's tool list grants tools.
Explicit domain/handle lists replace model values. A nondefault option
without route support refuses bind, never silently widens it. Single-search
routes retain their one-call limit; a provider without a count parameter
accepts only the default. Local fetch uses its node's frozen limits on every
route.

### 3.5 Line tools

The settings document's `line_tools` table takes precedence over deployment
line tools: `LINE_TOOLS` on Workers or `line_tools` in native `host.toml`
(chapter 02 §4.8). Native does not resolve named secrets. A required
`bearer_secret` refuses startup for deployment tools or line activation
for settings tools. A template `tools` entry `mcp:<id>` refuses the hosted
bind.

### 3.6 Runners

A hosted home reaches the runners it paired through the deployment's
`RUNNERS` variable on Cloudflare, or on native `plak-host` through the merge
of static `[runners.*]` tables in `host.toml` and dynamic entries in
`runners_file` (default `<state_dir>/runners.toml`, mode `0600`, `O_NOFOLLOW`),
where static `host.toml` entries always take precedence (chapter 02 §§3, 4.8).

### 3.7 `runner.toml`

Read `<home>/runner/runner.toml` at startup and recheck host admission on
bind. `hosts` accepts only lowercase hyphenated UUIDs; ordinary
`plak-runner allow` changes only that key. Edge uplinks are configured either
under singular `[edge]` or under named `[edges.<name>]` tables, never both
simultaneously. Each named edge key MUST be 1 to 64 ASCII bytes matching
`[a-z0-9][a-z0-9_-]*`, and relay `url` and pinned `host_keys` values MUST be
unique across `[edges]`. Every edge table supplies `url`, `key_file` and
`token_file`, and admits only a host id present in both `hosts` and that
edge's own `host_keys` map. The `url` is WSS, or WS only on literal
`127.0.0.1` or `[::1]`, without userinfo, query or fragment. Key and token
files are absolute private paths, never inline. One line in `token_file` is
the raw bearer for native relay admission; two lines supply the Access client
ID and secret. Neither replaces the pinned carrier (chapter 04 §2.9).
`plak-runner allow --edge-key [--name <edge>]` records that consent; changing
or removing it invalidates only that edge's channel. Optional `[telemetry]`
configures a direct read-only mTLS 1.3 listener (`listen`, `allow_lan` default
`false`, dedicated `key_file` distinct in both path and SPKI from every edge
key and protected runner file, non-empty `authorized_clients` Ed25519 public
key allowlist, and `include_processes` default `true`); live policy
revalidation against `runner.toml` terminates revoked streams and blocks
re-authentication without restart. Native client configs (`config.toml`) accept
optional `[machines.<name>]` entries (`addr`, `public_key`, `client_key_file`,
`runner_id`, `allow_lan` default `false`). Unknown keys refuse;
absence supplies no roots, so serve refuses. Roots and optional carried-copy
storage must be absolute and cannot overlap the product home or each other
(copies versus roots). VCS uses those same roots; absent `copies` refuses
incoming carried copies.

Use configured HOME/PATH or runner defaults, not host values. With no
`path`, the `connect` that starts the daemon probes a login shell once,
bounded, in a separate process group, killed on answer or deadline; a
foreground `serve` keeps the `PATH` it was started with. There is no shell
key.
`idle_exit_seconds` defaults to 300; idle requires no active connection or
stream, live service, running or orphaned job, job terminal its host has not
read, pending foreground cleanup, or unacknowledged answer or tombstone.
Chapter 04 §2.9 owns the quota rules.

Discover effective roots/default/copies through paired `workspace.options`.
Discovery is read-only, bounded, sorted, deduplicated and
explicit about truncation. It scans only the configured roots; the first
root is the default. Git metadata and links remain inside the roots
and outside home, without invoking Git or writing. Selection freshly
validates an absolute canonical UTF-8 directory on the runner; protection
checks precede existence.

## 4. Templates

A hosted home's templates are the settings document's `templates` entries,
keyed by template name: `[a-z][a-z0-9-]{0,31}` and not a reserved name
(`crates/hosting/plakd-wire-types/src/topology.rs`). An `openai-compat`
template binds a non-empty model literal, omits `effort`, and accepts only
`direct` or `plakous-default` (which binds direct).

| field | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `account` | string | `(required)` | a provider kind: codex\|chatgpt\|grok\|supergrok\|xai-oauth\|claude\|openrouter\|openai\|openai-compat\|anthropic\|xai-api; a named account (codex/work) refuses admission naming the template; an unknown kind refuses at bind | Provider kind the copy runs on. The session holds the named account per kind (chapter 02 §4.4.1); a spawn binds the session's account for this kind. |
| `model` | string | `(required)` | non-empty; checked when the line binds, not at settings admission; openai-compat binds a literal without discovery | Exact model id. |
| `effort` | string or null | `null` | none\|low\|medium\|high\|xhigh\|max\|ultra; Codex offers low through max (never ultra); none is an explicit API effort, not an omitted one; openai, anthropic and xai-api require a level on the model's published ladder; claude and grok take only a level their enrolled model has; openrouter never takes none; openai-compat requires omission | Reasoning effort; an unknown or unsupported level refuses at bind, not at settings admission. |
| `processing_tier` | string or null | `null` | priority\|ultrafast; codex kind only; the exact account and model must advertise the tier at bind | Request a named Codex processing tier. Null is Standard. A child runs on its own template's tier, never its parent's. |
| `composition` | enum | `(required)` | direct\|plakous-default\|code-mode-js\|code-mode-py; openai-compat accepts only direct or plakous-default | How the model composes the product tools: direct calls one at a time, or a Code Mode cell that calls them, in JavaScript (code-mode-js) or Python (code-mode-py). The aliases in §3 load here too. plakous-default uses the versioned Plakous-recommended tool presentation for this provider/model; the resolved presentation is pinned for the session and does not select or substitute a model. |
| `protocol` | enum | `(required)` | auto\|chat\|responses\|messages; anything but auto is OpenRouter-only | Wire protocol pin for an OpenRouter model whose family the gateway reports wrongly. |
| `description` | string | `(required)` | non-blank for a template named in a working_set | The spawn card a parent routes on: what this agent is for, in the parent's words. |
| `max_tier` | enum | `(required)` | read_only\|mutate | Edit ceiling: mutate admits Plak file writes; read_only refuses them but permits process tools. Neither is an OS sandbox. A spawn request above the ceiling is clipped, not refused. |
| `tools` | array of string | `(required)` | web_search\|web_fetch\|x_search\|fetch_url\|image_gen, none twice; a child gets exactly its own list, never its parent's | Optional tools enabled by name after the core tools; options come from the document's `tools` policy. Each is resolved against the route when a session or child binds, and a tool the route cannot serve refuses the bind. |
| `spawns` | array of string | `(required)` | names of templates in the document | The templates a copy of this template may spawn; its own name is never on its menu. Empty is a leaf with no spawn_agent. The root spawns its profile's working_set instead; this list applies where the template runs as a child. |
| `may_adopt` | bool | `(required)` | true or false | Whether a copy may adopt a sealed candidate out of its own subtree; it grants nothing to a copy that cannot spawn. |
| `delegation` | enum | `(required)` | explicit\|proactive | Whether the model is told to delegate unprompted or only when asked. |
| `cost_tier` | integer or null | `null` | 0..=255 | Static label a parent sees on the spawn card; never a measured cost. |
| `max_turns` | integer or null | `null` | 1 or more | Turn budget for a copy of this template. |
| `requires_native_mint` | bool | `(required)` | true or false | A spawn of a template that sets it refuses `mint_unavailable`. |
| `runner` | string or null | `null` | a paired runner name | A root template's runner must be the session's. A spawn of a template that sets it refuses `mint_unavailable`; `spawn_agent`'s `machine` places a child instead. |
| `show_model` | bool | `(required)` | true or false | Put the model id on the spawn card next to the description. |
| `compaction_trigger_percent` | integer or null | `null` | 1..=100 | Lower-only compaction trigger, overriding the document's value for this template's lines. |

`account` and `model` are required. Settings admission refuses an
out-of-range `compaction_trigger_percent` in the document or a template. The
trigger does not enter the frozen roster digest or require a new epoch.
Creating a session refuses when a template reachable from the root or the
working set through `spawns` is missing. A self-only spawn list is a leaf,
not adoption authority; cycles respect depth. The exact Codex model and
account advertise the tier at bind, with no substitution and no dependence
on whether the node can spawn. Check tools in order and refuse duplicates.
The child uses its own list, not a comparison to its parent's.

## 5. Named load and save errors

Give migration hints for retired TOML syntax, never accept it. A settings
push whose body cannot be read answers a bare `400`; one that fails decoding
or admission answers `400` with its reason as a text body.

A settings push replaces the whole document under `If-Match` on the current
revision; a stale revision writes nothing (chapter 02 §3.1). Validate the
complete document before publishing it.

## 6. Epoch and digest rule

Freeze root and the resolved epoch policy, roster and transitive working-set
closure. The epoch digest covers the root bind, `root_delegation`, the frozen
bounds including `max_attempts`, workspace idle policy, the working set and
the resolved roster (`crates/hosting/plakd-core/src/orchestration/epoch.rs`).
Reopen uses frozen bytes, not live settings. A settings push applies to new
sessions only: each tree reads the settings revision it pinned at creation
(chapter 02 §2.2), so no key changes a running line. An explicit Fork starts
a separate tree; repair carry stays explicit, lease- and identity-fenced and
never auto-prompts.
