# Configuration

Three things configure the hosted product:

- the **hosted settings document**, a JSON document the host's owner pushes
  to the running host;
- the **deployment**: Worker variables and secrets on Cloudflare, or the
  `run.sh` flags locally;
- the files of the machines around it: the gateway's **`gateway.toml`** and
  the runner's **`runner.toml`**.

## The hosted settings document

Home stores one settings document per host. The HTTP `ETag` tracks edits:
it starts at `"0"` and changes with each successful push. Keep the JSON
`revision` at `1`: it describes the document format. New sessions use the
updated templates; existing sessions keep the settings they started with.

### Reading and pushing

| Request | Who | Notes |
| --- | --- | --- |
| `GET /admin/settings` | Owner | The document (`null` before the first push) with the revision as a strong `ETag`. |
| `PUT /admin/settings` | Owner | Requires `If-Match: "<revision>"`. Answers `204` with the new `ETag`. |
| `GET /api/settings` | Allowlisted browser principal | `{"revision", "document"}` with the `ETag`. |
| `PUT /api/settings` | Allowlisted browser principal | Requires `If-Match` and a same-origin `Origin`. May change everything except `principals` and `line_tools`, which only the owner's `PUT /admin/settings` changes. |

A missing `If-Match` answers `428`, a stale one `412`, and a document that does
not parse or validate `400`. The body is at most 1,000,000 bytes. A document
cannot set runner pins; pairing does (see [Runners](runners.md)). Removing a
principal closes that principal's open wire sockets.

On Cloudflare the owner authenticates with the Access service token named by
`ACCESS_ADMIN_CLIENT_ID`; locally with `Authorization: Bearer <owner-token>`.
[Getting started](getting-started.md#push-settings) has a complete example
document and push command.

### Top-level keys

Include each key unless it is optional or its type allows `null`. Unknown
keys are refused at every level.

| Key | Type | Meaning |
| --- | --- | --- |
| `revision` | `1` | The document format. Any other value is refused. |
| `default_profile` | profile | The profile a new session uses when it names none. |
| `profiles` | object of profiles | Named profiles a new session may select by exact name. |
| `templates` | object of templates | Agent templates by name. |
| `prompts` | `{"variant": "parity" \| "legacy"}` | The reviewed base prompt family variant. |
| `tools` | tool policy | Optional-tool policy, below. |
| `principals` | array of strings | Browser principals allowed to use the host: Access emails, `service:<client id>` for an Access service token, or the local principal. Each is 1 to 256 printable ASCII characters, without duplicates. |
| `subagents` | bool | Whether lines are told they may delegate. |
| `max_model_rounds` | 1 to 1024 | Model rounds allowed in one turn. |
| `compaction_enabled` | bool | Whether hosted lines compact automatically. A client can also compact an idle session with the wire `compact` intent. |
| `compaction_trigger_percent` | 1 to 100 or `null` | The share of the input window at which a hosted line compacts automatically. `null` uses the agent's default threshold. |
| `openai_compat` | endpoint, optional | The home's OpenAI-compatible Chat endpoint; see [`openai_compat`](#openai_compat). Leave the key out when the home has none. |
| `api` | `{"full_window": bool}`, optional | `full_window: true` binds `openai`, `anthropic` and `xai-api` templates to the model's full input window instead of its long-context price threshold. `false` when left out. |
| `orchestration` | object, optional | Tree bounds a new session freezes: `max_depth` 1 to 4 (default 1), `max_children` 1 to 64 (8), `max_nodes` 1 to 65 (32) and `workspace_idle_seconds` 1 to 65535 (600). `workspace_budget_mib` 1 to 65535 (4096) is a disk budget Home keeps but no session uses yet. |
| `line_tools` | object, optional | MCP servers, external agents and tool exposure per template. Replaces [`LINE_TOOLS`](#line_tools) for this home. Only the owner's `PUT /admin/settings` changes it. |

### Profiles

| Key | Type | Meaning |
| --- | --- | --- |
| `root` | template name or `null` | The root template. A session needs one. |
| `working_set` | array of template names | Up to five distinct templates the root may spawn, shown sorted by name. Each needs a non-empty `description`. |
| `root_composition` | composition or `null` | Overrides the root template's composition. |
| `display_name`, `summary`, `tags` | optional | Human text for a client to show; see [Human metadata](#human-metadata). |

### Templates

A template name is 1 to 32 characters: a lowercase letter, then lowercase
letters, digits or hyphens. A few names are reserved. The document carries every field; hosted lines admit only part of the
range, and refuse the rest when the line is built.

| Key | Type | Hosted behavior |
| --- | --- | --- |
| `account` | account kind | One of `codex`, `claude`, `grok`, `openai`, `anthropic`, `xai-api`, `openrouter`, `openai-compat`. A kind, never a named account. `openai-compat` needs the [`openai_compat`](#openai_compat) table. |
| `model` | string | The exact model id. See [Providers and accounts](providers-and-accounts.md#hosted-routes). |
| `effort` | string or `null` | `none`, `low`, `medium`, `high`, `xhigh`, `max` or `ultra`. The `anthropic` and `xai-api` routes require one the model publishes. |
| `processing_tier` | string or `null` | `null` for Standard. Only Codex accepts `priority` or `ultrafast`, and only when the model catalog offers the tier. |
| `composition` | composition | `direct`, `plakous-default`, `code-mode-js` or `code-mode-py`. `plakous-default` selects `code-mode-js` for models enrolled for Code Mode and `direct` for other models. |
| `protocol` | `auto`, `chat`, `responses`, `messages` | OpenRouter supports all three protocols and resolves `auto` to `chat`. Other routes require `auto`. |
| `description` | string | The card a spawning model reads. |
| `max_tier` | `read_only`, `mutate` | The template's capability ceiling. |
| `tools` | array | Optional tools the route serves: `web_search` on every route but `openai-compat`; `web_fetch` on `claude` and `anthropic`; `x_search` on `grok` and `xai-api`; `image_gen` on `codex`, `openai`, `grok` and `xai-api`; `fetch_url` on every route. Any other tool refuses the line. Configure MCP servers and external agents through [`line_tools`](#top-level-keys) or `LINE_TOOLS`. |
| `spawns` | array of template names | What this template may spawn when it runs as a child. |
| `runner` | runner name or `null` | For the root, it must match the session's runner if set. A child template must leave it `null`. |
| `may_adopt` | bool | The root can adopt sealed candidates. A child also needs spawn authority and `may_adopt: true` to adopt from its subtree. |
| `delegation` | `explicit` or `proactive` | How the prompt states when to delegate. |
| `cost_tier` | 0 to 255 or `null` | Shown on the template card. |
| `max_turns` | positive integer or `null` | A child attempt that spends its turn budget without submitting ends blocked and keeps partial work. `0` is refused. |
| `compaction_trigger_percent` | 1 to 100 or `null` | Overrides the document's trigger for lines of this template. `null` inherits it. |
| `requires_native_mint` | bool | A child whose template sets it is refused. |
| `show_model` | bool | Shows the model on the template card. |
| `display_name`, `summary`, `tags` | optional | Human text for a client to show; see [Human metadata](#human-metadata). |

Choose Code Mode with the template's `composition` or a profile's
`root_composition` override. A line keeps its initial composition for life.
A Code Mode line shows the model only `exec` and `wait`: the model writes a
JavaScript (`code-mode-js`) or Python (`code-mode-py`) cell that calls the
line's other tools, the runner's coding tools among them. A cell that is
still running when its yield window ends keeps running; the model observes it
with `wait`, in the same turn or a later one. Each tool a cell calls shows in the session as its
own row under the cell. A cell may call `image_gen`; it gets the tool's text,
and the image is written to the workspace once. On a root line with
`external_agents`, its cells call the six external agent tools; a cell
restored after the line restarted never sends a spawn or a message twice,
and is told when a spawn's outcome is unknown.

### Human metadata

A profile and a template may each carry text for a client to show beside the
name. The host stores it and returns it with the document; it never reaches a
prompt, a tool or a spawn card.

| Key | Type | Bound |
| --- | --- | --- |
| `display_name` | string, `null` or omitted | 1 to 64 characters. |
| `summary` | string, `null` or omitted | 1 to 200 characters. |
| `tags` | array of strings, or omitted | At most 8 tags of 1 to 32 characters each. |

A character is one Unicode scalar value, and none may be a control character.
A value outside its bound refuses the whole document with `400`. An absent
value is left out of the document the host returns, so a document saved
without these keys reads back unchanged.

### `openai_compat`

One OpenAI-compatible Chat Completions server, such as `llama.cpp`, vLLM or
Ollama, that `openai-compat` templates use. The gateway dials it, so the
address is the one the gateway machine reaches, and `gateway.toml` must name
the same `base_url`; see [the gateway guide](gateway.md#a-local-or-lan-model-server).

| Key | Type | Meaning |
| --- | --- | --- |
| `base_url` | string | The server's base URL; the route posts to `<base_url>/chat/completions`. HTTPS, or plain HTTP to a numeric loopback, private (`10/8`, `172.16/12`, `192.168/16`), tailnet (`100.64/10`) or IPv6 unique-local (`fc00::/7`) address. A host name or public address over plain HTTP is refused. |
| `context_window` | positive integer | The context window, in tokens, every model on this server is treated as having. Must exceed `max_output_tokens`. |
| `max_output_tokens` | positive integer, optional | Completion tokens reserved and requested per round. `4096` when left out. |
| `reasoning_field` | bool, optional | Reads the server's visible reasoning fields. `false` when left out. |
| `strict_tool_schemas` | bool, optional | Sends the optional `strict` field on tool functions. `false` when left out. |

An `openai-compat` template names the server's model literal in `model`,
leaves `effort` `null`, and uses the `direct` or `plakous-default`
composition. The document holds no key: a server that needs one gets it from
the gateway's `openai-compat` API key.

### Tool policy

| Key | Meaning |
| --- | --- |
| `web_search_max_uses` | 1 to 20. |
| `web_search_allowed_domains`, `web_search_blocked_domains` | At most one of the two may be non-empty. |
| `x_search_allowed_handles` | Array of strings. |

## Deployment variables

On Cloudflare, `deploy.py` renders the Wrangler configuration from an
owner-private env file outside the checkout. `deploy.py deploy` uploads no
Worker secrets, so run `deploy.py secrets` after creating or rotating
`GATEWAY_KEY`, `ACCESS_ADMIN_CLIENT_ID` or `RUNNER_EDGE_KEY`.
The script's docstring lists every key;
production keys start with `PLAK_HOST_` and the preview environment's with
`PLAK_PREVIEW_`. The ones you will set:

| Key | Meaning |
| --- | --- |
| `NAME`, `WORKERS_DEV`, `ROUTE`, `ROUTE_ZONE` | Worker script name and where it is served. |
| `ACCESS_ISSUER`, `ACCESS_BROWSER_AUD`, `ACCESS_ADMIN_AUD` | The Access team origin and the two distinct application audiences. |
| `WEB_ORIGIN` | The exact HTTPS origin browsers use. |
| `GATEWAY_SERVICE_ID` | The Workers VPC service of the credential gateway ([gateway](gateway.md#private-workers-vpc-binding)). |
| `GATEWAY_KEY_FILE` | File holding the gateway caller key (Worker secret `GATEWAY_KEY`). Lines refuse admission without it. |
| `ADMIN_CLIENT_ID_FILE` | File holding the owner's Access service-token client ID (Worker secret `ACCESS_ADMIN_CLIENT_ID`). |
| `ASSETS_DIR` | Optional absolute path to a web client build. |
| `RUNNER_LINK_SCRIPT`, `HOME_ID`, `RUNNERS`, `RUNNER_EDGE_KEY_FILE` | Runner pairing; see [Runners](runners.md). |
| `LINE_TOOLS` | Optional one-line JSON: MCP servers, external agents and tool exposure per template. |
| `CODE_MODE_HEAP_MIB` | Optional JSON such as `{"javascript": 16, "python": 32}`: the heap bound in MiB of each JavaScript cell and each Python session of a Code Mode line, 1 to 4096. A bound you omit or set to `null` keeps its default, 16 and 32, which fit Cloudflare; a self-hosted workerd may raise them (`run.sh` reads `PLAK_LOCAL_CODE_MODE_HEAP_MIB`). Any other value refuses every line until you fix it. |
| `LINE_WARM_MS` | Optional whole milliseconds a root agent keeps its session in memory after a turn, so a follow-up within that time skips setting it up again: 600000 (10 minutes) when unset, at most 840000; `0` or any other value releases it at once. See [Limits and scaling](limits-and-scaling.md#agent-start-up-under-bursts). |
| `ACCESS_BROWSER_SERVICE_CLIENT_ID` | Optional client ID of one Access service token the host admits as the browser principal `service:<client id>`, for the `plak` CLI ([CLI](cli.md)). The settings document must list that principal. |
| `HOME_TEST_HOOKS` | Preview only; `check-config.py` refuses it elsewhere. |

`CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN` come from the process
environment. The local host takes its configuration from `run.sh` flags
instead; see [Getting started](getting-started.md#run-the-local-host).

### `LINE_TOOLS`

`LINE_TOOLS` gives named settings templates Streamable HTTP MCP servers and
external agent tools. `lead` below is a template name; `root` is reserved.
Unlisted templates get no MCP servers. A settings
document with a `line_tools` key of the same shape replaces it for that home,
so you can edit the tools with the settings; the secrets it names still come
from the Worker. Home refuses a `line_tools` table that names a template or
server the document lacks, or that sets an `Authorization` header instead of
`bearer_secret`.

```json
{ "templates": { "lead": { "mcp": ["lebop"], "external_agents": true } },
  "mcp": { "lebop": { "url": "https://lebop.example/mcp", "binding": "LEBOP",
    "bearer_secret": "LEBOP_TOKEN", "headers": { "X-Lebop-Workspace": "ws-1" },
    "tools": ["search"] } } }
```

- A server is reached over the service binding `binding` names, else over
  Fetch to its `https://` URL. `bearer_secret` names the Worker secret sent as
  `Authorization: Bearer`; put it with `wrangler secret put`. `tools` is an
  optional allowlist. Tools register as `mcp__<server>__<tool>`.
- `"gateway": true` keeps the bearer in the credential gateway instead of
  a Worker secret: add `[mcp.<server>]` with the same `url` to
  `gateway.toml` and run `plak-gateway key set mcp-<server>` (`_` in the
  server id is spelled `-`). The gateway relays only POST and the closing DELETE to that
  exact URL, audits each one and honors `plak-gateway disable`. Such a server
  names no `bearer_secret` or `binding`.
- `binding` and `bearer_secret` may not name the Worker's own bindings,
  secrets or variables.
- Optional tools are deferred by default: the prompt lists each namespace
  (`sessions`, `web`, `image`, `amp`, `mcp:<server>`) with its count, and the
  model finds them with `tool_search` and runs them with `tool_call`, or in
  Code Mode with `tools.search` and `tools.call` inside `exec`. Set a
  server's `"exposure": "eager"`, or a template's
  `"exposure": { "web": "eager" }`, to present those tools up front. A line
  keeps the exposure it was created with.
- Home keeps each server's tool listing for an hour, so a line builds its
  tools without waiting on the server and refreshes a stale listing in the
  background; saving settings forgets every listing. A server that cannot be
  listed is left out of that line and reported degraded; it never holds up
  the line or the other servers.
- `root_external_agents` defaults to `false`. All roots, even those using
  unlisted templates, inherit it unless their template sets `external_agents`
  to `true` or `false`. Spawned children never get these tools.
  `external_agent_default_mode` sets the default `agent_mode` for spawns.
  Enabling the tools gives a root line `external_agent_spawn`, `_wait`,
  `_list`, `_status`, `_read` and `_send`, which run Amp threads with the
  gateway's `amp` key and spend that account's credits.

## `gateway.toml`

`$PLAK_HOME/gateway.toml` configures `plak-gateway serve`. `plak-gateway init`
writes it with every key; an absent file means the defaults. Do not put
secrets in it.

| Key | Default | Meaning |
| --- | --- | --- |
| `socket` | `$XDG_RUNTIME_DIR/plak/gateway.sock`, else `$PLAK_HOME/gateway/gateway.sock` | The Unix socket, an absolute path. |
| `listen_tcp` | none | One `<ip>:<port>` TCP listener; loopback or tailnet unless `allow_non_tailnet`. |
| `state_root` | the state home | Where the subscription store lives. When set it must be the state home byte for byte: `$XDG_STATE_HOME` when set, non-empty and absolute, else `$HOME/.local/state`. A trailing slash or a symlink's other name is refused. |
| `audit_retention_days` | `30` | 1 to 365. |
| `max_inflight` | `256` | In-flight calls across callers, at least 1; capped at 256 per enabled listener. |
| `max_inflight_per_caller` | `128` | In-flight calls per caller, at least 1. |
| `max_inflight_per_account` | `16` | Concurrent model requests per account across sessions and agents, 1 to 64. The gateway returns `busy` if the queue fills or the wait times out. [Hosted lines retry](limits-and-scaling.md#gateway-accounts). |
| `max_request_body_bytes` | the server default | The largest request body accepted. |
| `allow_non_tailnet` | `false` | Admits a TCP address outside loopback and the tailnet. A wildcard address is never admitted. |
| `[mcp.<server>]` `url` | none | One MCP server whose bearer the gateway holds as account `mcp-<server>` and relays only to this exact URL by POST or the closing DELETE. A `line_tools` server with `"gateway": true` uses it. |
| `[openai_compat]` `base_url` | none | The OpenAI-compatible server the gateway relays the `openai-compat` account to, under the same rules as the settings document's [`openai_compat`](#openai_compat) `base_url`. Unset, the gateway has no such account. |

API keys stay in `$PLAK_HOME/secrets/`, not in this file.

## `runner.toml`

`$PLAK_HOME/runner/runner.toml` configures `plak-runner`. Unknown keys are
refused.

| Key | Meaning |
| --- | --- |
| `roots` | Absolute workspace roots hosts may use. A workspace outside every root is refused. |
| `copies` | Where copies carried from another runner are kept; unset, the runner takes none. |
| `path` | The `PATH` the runner's processes start with; unset, a login shell is asked once when the daemon starts. |
| `home` | The `HOME` the runner's processes start with; unset, the user's. |
| `hosts` | Host home IDs paired with this runner. `plak-runner allow` adds to it. |
| `idle_exit_seconds` | How long the daemon stays up with nothing to keep. Default 300. |
| `[edge]` | Single-host outbound uplink: `url`, `key_file`, `token_file` and the `host_keys` table of pinned host public keys by home ID. Mutually exclusive with non-empty `[edges]`. See [Runners](runners.md#3-the-runners-key-token-and-consent). |
| `[edges.<name>]` | Multi-host outbound uplinks keyed by edge name (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`). Each entry takes `url`, `key_file`, `token_file` and `host_keys`. Mutually exclusive with `[edge]`; relay `url` and pinned `host_keys` must be unique across edges. See [Pair one runner with multiple hosts](runners.md#pair-one-runner-with-multiple-hosts-edgesname). |

## Environment variables

| Variable | Read by | Meaning |
| --- | --- | --- |
| `PLAK_HOME` | gateway, runner | The product home, default `~/.plak`. Must be absolute. |
| `XDG_STATE_HOME` | gateway, `run.sh` | The state home, default `~/.local/state`. Holds subscription logins and the local host's state. |
| `XDG_RUNTIME_DIR` | gateway | Where the default socket goes. |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY`, `AMP_PAT` | gateway | Override the default account's stored key. |
| `PLAK_RUNNER_EDGE_CHANNELS` | runner uplink | Channels one uplink serves at once, 1 to 128, default 128. The uplink declares it to the relay. |
| `PLAK_WASM_WORKERD` | `run.sh` | The `workerd` executable, default `workerd` on `PATH`. |
| `PLAK_VERSION`, `PLAK_RELEASE_BASE`, `PLAK_SKIP_ATTESTATION` | `install.sh` | The release to install, a mirror base URL, and skipping the attestation check. |
