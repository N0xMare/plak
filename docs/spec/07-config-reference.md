# Configuration reference

Code owns the schema and rendering: see `CONFIG_KEYS` and `CONFIG_SECTION_DOCS`
in `bin/plakd/src/product_config/keys.rs` and `TEMPLATE_FIELD_DOCS` in
`bin/plakd/src/product_config/templates.rs`. The pinned tables below match
code. Usage belongs in the [configuration guide](../user-guide/configuration.md).

## 1. Files and discovery

`PLAK_HOME` must be absolute when set; otherwise use `$HOME/.plak`. Only
`config.toml` and `agents/*.toml` overlay from projects; credentials and
state stay at home. Select the nearest ancestor with a real nonempty
`.plak` containing a config file or agents directory; skip both the selected
and default homes. Imports and attached maintenance start from the recorded
workspace, not the invoking cwd.

Trust is atomic and keyed by canonical project root
(`trusted-projects.toml`); missing or malformed trust grants nothing.
An untrusted overlay is ignored with a warning. Validate the global layer
and all its template references independently first. A trusted overlay
replaces supplied keys and whole same-stem templates. Project config references
resolve against the merged set; a missing name is a load error.

Home-only keys still validate but warn, do not apply and keep
user/default provenance; `keys.rs` and `forward.rs` own that classification.
Project CLI writes to these keys refuse. Hidden stems and non-TOML files are
skipped; invalid/reserved names refuse. The file stem is the template name.

User profiles contain only a template root and nonempty working set.
Omit malformed, dangling and built-in-shadowing files from the list with a
reason. Built-ins are read-only. Defaults apply at genesis, not by changing
an existing binding. Remote Use now affects its session only.

Configured capabilities are not authority to bind or substitute an account,
model or evaluator. The normalized exact `vertical[/name]` selects the
credential and budget, never a sibling slot; bare defaults keep their stored
spelling. See chapter 02 §§2, 4.6 for backup, host install and startup, and
chapter 04 §§2.9, 4.6–4.7 for distinct runner and host authority.

Host auto-start uses only the curated `INPUTS` in
`bin/plakd/src/environment.rs` and the selected public home. It never
forwards API-key or proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`,
`NO_PROXY`, `ALL_PROXY`, including lowercase), which can carry credentials.
`SYSTEMD_UNIT_PATH` is only for unit lookup; test-hooks builds add only
isolated fixture inputs.

## 2. Grammar

TOML syntax is accepted, but only the closed keys, types and choices in
§§3–4. Duplicate, unknown, mistyped or invalid input refuses with a named
source and location, never a lenient fallback. An unreadable configuration
refuses creation and fresh compilation, not merely topology; import checks
the recorded workspace first. Removing a key/file restores defaults.
Recommendation aliases are presentation, not admission. Ambiguous bare
`xai` refuses; use the explicit subscription or API vertical.

## 3. `config.toml`

Only the fifteen scalar-key sections below and the three named families
in §§3.4–3.6 load. Named families
are file-authored; scalar saves preserve them, and show renders the tool/server
tables. Absence of unset host/web sections is preserved on save; clearing
their last key removes the empty table. Doctor reports present host, runner
and web sections, even empty, and checks all templates without dialing.
Binding refusal never changes configuration.

Store caps govern retained state, not disk size, and do not prune.
Refuse a CLI cap at or below its settlement threshold; warn at the ordinary
threshold alone. Hand edits can bypass this check but startup/doctor diagnose
it without rewriting. Session counts have no settlement reserve; aggregate
hard caps also stop growing settlement and recovery (chapter 01 §5).

The home-only `[openai_compat]` table binds one account, with no named
variants or discovery. The endpoint allows plain HTTP only to a numeric
loopback or private address literal (chapter 04 §2.7); use publicly trusted
HTTPS otherwise. A hosted home carries the table, without a secret
reference, in its settings document, and its gateway names the same base URL
under `[openai_compat]` in `gateway.toml` and holds the optional bearer as
its `openai-compat` API key. The bearer is gateway-held on the exact POST
pin; changing the URL requires a gateway restart and never retargets saved
sessions.

A hosted settings document carries `api.full_window` and the
`orchestration` keys `max_depth`, `max_children`, `max_nodes`,
`workspace_idle_seconds` and `workspace_budget_mib` with the bounds and
defaults below; Home refuses a value outside its range naming the key, and a
new hosted session freezes them into its epoch. Each is optional, and a
document at its defaults reads back without it. A hosted session freezes
`workspace_budget_mib` but nothing enforces it until the runner reports
checkout sizes. The document's optional `line_tools` table replaces the
deployment's `LINE_TOOLS` (chapter 02 §4.8) for that home.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `openai_compat.base_url` | string | `(unset)` | HTTPS, or HTTP to a loopback or private address literal; home-scoped | Base URL; the route appends /chat/completions. |
| `openai_compat.api_key_secret` | string | `(unset)` | named secret; home-scoped | Optional gateway-held bearer by secret name, never literal key text. |
| `openai_compat.context_window` | integer | `(unset)` | positive tokens, greater than max_output_tokens; home-scoped | Operator-declared context window for model literals on this endpoint. |
| `openai_compat.max_output_tokens` | integer | `4096` | 1..=4294967295; home-scoped | Reserve and request at most this many completion tokens. |
| `openai_compat.reasoning_field` | bool | `false` | true or false; home-scoped | Read visible reasoning fields without requesting a reasoning effort. |
| `openai_compat.strict_tool_schemas` | bool | `false` | true or false; home-scoped | Emit the optional strict field for tool functions. |
| `root.composition` | enum | `(unset)` | direct\|plakous-default\|native-ptc\|js-ptc\|py-ptc\|py-sdk | Root-only composition override for the exact root account/model tuple, validated against its account/model. Changing root.agent or applying a profile clears it. Children keep their own template composition. py-sdk uses the typed Python SDK and is not valid in child templates. |
| `root.agent` | string | `(unset)` | names an agents/<name>.toml file; [a-z][a-z0-9-]{0,31}, and never a section name | Template a new session binds at genesis; unset leaves the tuple to the CLI flags or the shell binding. |
| `roster.working_set` | array of string | `[]` | 0..=5 names, no duplicates, each a template file with a description | Templates the root may spawn this epoch; every other node spawns from its own template's spawns list. |
| `orchestration.subagents` | bool | `true` | true or false | Whether the topology tools are compiled into the root catalog at all. |
| `orchestration.max_depth` | integer | `1` | 1..=4 | Deepest node the tree admits, counting the root as depth 0. |
| `orchestration.max_children` | integer | `8` | 1..=64 | Active or undelivered direct children; dormant children release slots. |
| `orchestration.max_nodes` | integer | `32` | 1..=65 | Root plus active, undelivered or recovery-required nodes. |
| `orchestration.workspace_idle_seconds` | integer | `600` | 1..=65535 | Idle seconds before lossless dormant-checkout reclamation. |
| `orchestration.workspace_budget_mib` | integer | `4096` | 1..=65535 | Soft fork-checkout disk budget in MiB; retains uncovered work. |
| `orchestration.child_retention_days` | integer | `7` | 1..=65535 | Days before a sealed dormant child conversation is retired, unless superseded by nonzero `runtime_store.child_retention_hours`. |
| `orchestration.child_retention_count` | integer | `128` | 1..=65535 | Dormant conversations retained; protected work refs never expire. |
| `orchestration.max_attempts` | integer | `64` | 1..=256 | Attempts one root prompt may open across the tree. |
| `orchestration.transient_resumes` | integer | `1` | 0..=2 | New continuation turns after transient failure per root user prompt or child attempt; 0 disables automatic continuation. |
| `orchestration.max_concurrent_requests_per_account` | integer | `8` | 1..=64 | Model requests one account may have in flight across the root and every descendant; excess requests wait in order for a slot. Takes effect on the next launch. |
| `orchestration.require_review_evidence` | bool | `false` | true or false | When true, adopt_candidate refuses unless its evidence names a subtree attempt that referenced the candidate. |
| `turn.auto_continue` | bool | `true` | true or false | Wake an idle interactive root when background processes finish or child results or questions arrive. Takes effect immediately; JSONL and children do not auto-continue. |
| `turn.max_model_rounds` | integer | `512` | 1..=1024 | Model rounds one root turn may run; the next round must answer without tools. A turn has no wall clock, so this is what stops a runaway turn. Takes effect when a session next attaches; a running turn keeps the cap it was admitted under. |
| `jobs.foreground_seconds` | integer | `30` | 1..=600 | Default process foreground budget before promotion. A fresh Codex exec_command start yields after its own yield_time_ms instead and is not governed by this setting. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `jobs.max_runtime_hours` | integer | `10` | 1..=24 | Hard runtime cap per background process. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `api.full_window` | bool | `false` | true or false | Admit direct API sessions (openai, anthropic, xai-api) under the model's full input window instead of the provider's price threshold. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `host.reload_requests` | bool | `false` | true or false; home-scoped | Permit this user's own processes to request a hosted-session reload (plakd session reload <session> --expect-binary <id>). The serving host records the outcome and points to the operator-managed host restart; replacing a client does not upgrade its sessions. |
| `compaction.enabled` | bool | `true` | — | Automatic transcript compaction when a session approaches its context bound. |
| `compaction.trigger_percent` | integer | `(unset)` | 1..=100; unset uses the route default | Lower the scheduled compaction trigger as a percent of the context window, within safe input bounds. A template override wins; existing sessions read the setting at their next fence. |
| `skills.enabled` | bool | `true` | true or false | Discover Agent Skills (<workspace>/.agents/skills, then ~/.agents/skills; both on the selected runner for a remote session, using that runner process's home, never the host's) when a session is constructed, list them in its instructions, let its read tool read files under that user skill root on the same machine, and give Claude-vocabulary sessions the Skill tool. Bound when a new session or spawn is constructed; exact reopen keeps the listing and tools it froze, and a fork, rebind or switch keeps the source session's on or off. |
| `runtime_store.max_sessions` | integer | `1024` | greater than 0, representable by the SQLite and platform integer ranges; home-scoped | Whole runtime-store session cap; includes children and archived sessions. Serving hosts read these limits at startup. |
| `runtime_store.max_checkpoints` | integer | `524288` | at least 16, representable by the SQLite and platform integer ranges; home-scoped | Whole runtime-store cap; checkpoints, not disk usage. Serving hosts read these limits at startup. |
| `runtime_store.max_objects` | integer | `4194304` | at least 16, representable by the SQLite and platform integer ranges; home-scoped | Whole runtime-store cap; objects, not disk usage. Serving hosts read these limits at startup. |
| `runtime_store.max_object_bytes` | integer | `4294967296` | at least 16, representable by the SQLite and platform integer ranges; home-scoped | Whole runtime-store cap; accounted object payload and edge bytes, not disk usage. Serving hosts read these limits at startup. |
| `runtime_store.retire_finished_children` | bool | `false` | true or false; home-scoped | Retire settled child runtimes after their result is consumed. Serving hosts read this at startup. |
| `runtime_store.child_retention_hours` | integer | `0` | 0..=65535; home-scoped | Override the child retirement age for all attached trees. Zero keeps each tree's epoch age. Serving hosts read this at startup. |
| `runtime_store.retire_requires_archive_receipt` | bool | `false` | true or false; home-scoped | Require a verified archive receipt for the exact child revision before retirement. Serving hosts read this at startup. |
| `telemetry.max_bytes` | integer | `536870912` | greater than 0; zero is refused as ambiguous. 536870912 is 512 MiB | Best-effort byte retention target for the main database, WAL and SHM; busy readers or unfinished sessions may keep it above target. |
| `telemetry.max_age_days` | integer | `90` | greater than 0; zero is refused as ambiguous | Retention cutoff for local analytics rows, in days. |
| `host.resume_after_loss` | enum | `(unset)` | hold\|continue; unset continues under plakd host and holds in embedded faces; home-scoped | Whether the root and sub-agents that lost their owner (a crash or a proven lease loss) hold for the operator's Resume or continue once by themselves with a new instruction turn, the root's restored queue draining too (chapter 03 §14.1). A loss that interrupted a continuation itself holds under either policy. Read when the root attaches and opens, and by plakd host's start scan, which opens eligible held roots under continue. |

| `web.allow` | array of string | `(unset)` | tailnet logins, no duplicates; unset admits no one; home-scoped | The tailnet logins (Tailscale-User-Login) plakd host --web admits through tailscale serve. Read when plakd host starts with --web. |
| `web.origin` | string | `(unset)` | https://<host>[:port], nothing after it; home-scoped | The exact origin tailscale serve publishes plakd host --web at; every request must name its host and a WebSocket upgrade its origin. Read when plakd host starts with --web. |
| `web.accounts_read` | bool | `false` | true or false; home-scoped; host restart required | Allow admitted web principals to read home account status and usage. Same-user sockets are trusted independently. Captured at host startup; restart to change it. |
| `web.credentials_write` | bool | `false` | true or false; home-scoped; host restart required | Allow confirmed operator credential mutations. Requires accounts_read; home-only, default off and captured at host startup. Credentials replace this user's machine-wide selected account, not the browser's credentials. |
| `web.config_read` | bool | `false` | true or false; home-scoped; host restart required | Allow admitted web principals to read home profiles, templates and allowlisted configuration. Same-user sockets are trusted independently. Captured at host startup; restart to change it. |
| `web.config_write` | bool | `false` | true or false; home-scoped; host restart required | Allow confirmed allowlisted home configuration, template and profile writes. Grants deferred execution through tools, on_mint and env. Requires config_read; home-only, default off and captured at host startup. |
| `web.files_read` | bool | `false` | true or false; home-scoped; host restart required | Allow admitted web principals to inspect saved workspaces and Changes. Exact file bytes may contain secrets. Same-user sockets are trusted independently; default off and captured at host startup. |
| `web.terminal` | bool | `false` | true or false; home-scoped; host restart required | Allow confirmed interactive operator shells as the runner user. Shells are not confined to the workspace. Same-user sockets are trusted independently; default off and captured at host startup. |
| `gateway.address` | string | `(unset)` | Required for hosts; unix:<absolute path> or tcp:<ip>:<port>; loopback, tailnet or allow_non_tailnet; home-scoped; host restart required | Where the host sends account and relay calls. `plakd host install` sets the default Unix socket. Standalone account administration without host configuration targets the local gateway service; neither mode opens credentials in-process. |
| `gateway.key_file` | string | `(unset)` | absolute path; single-link regular file owned by euid, mode 0600 (no symlink/hardlink, max 16 KiB); home-scoped; host restart required | The caller key file for a configured gateway address. A tcp address defaults to the home secrets gateway.key; a unix address sends a key only when this is set, and a same-UID unix peer without one is the local administrator. Captured at host startup. |
| `gateway.allow_non_tailnet` | bool | `false` | true or false; home-scoped; host restart required | Admit a tcp gateway address outside loopback and the tailnet ranges. Default false. Captured at host startup. |

Web capabilities load from the home at startup; UI reload does not reread
them. See chapter 04 §2.10 for independent file/terminal grants and enforced
CSP, and §2.11 for gateway scope. Gateway inflight cannot exceed summed
listener caps; warn and clamp, with separate listener backpressure.
Upgrade preflight validates the startup home config and user templates.

Inspection limits are fixed, not config (§3.7 and chapter 04 §2.6).
Retained telemetry includes terminal facts, not guaranteed producer coverage:
report `complete:false` without whole-home proof even for empty windows,
and distinguish null and unavailable from zero. Console reuse of fresh,
exact-fenced legacy observations is one-way; bound provider reads inside
the console deadline. OpenRouter uses its discovered context less reserved
output and eligible endpoint limits, not the direct API full-window switch
or an implicit cost cap.

### 3.1 Bounds are closed ranges

Bounds are closed; load and set name and refuse out-of-range values rather
than clamp. Snapshot finalization clamps already-resolved tree inputs for
defense in depth. Changing a ceiling requires a code and spec change.
Per-account concurrency is home-scoped, launch-bound and not epoch identity.
Writer mode and cell spawn budget are fixed, not config; retired keys reject.

The `1..=600` foreground budget is promotion, not a kill timer. A fresh Codex
start yield is not governed by it (chapter 01 §8.5). Render the job bounds that
govern each process presentation from the stored construction/rebind values;
invalid reopen facts refuse. Separate start/poll/write observation bounds,
including notice-aware quiet repeats, are in chapter 01 §8.5. JSONL
`background` is a one-shot action, not a future-call default.

### Console limits

Welcome and admission use the same immutable limits, not config keys.
Match the exact protocol; terminal DTOs do not grant terminal access.
Capacity and rate refusals keep connections open and preserve consent
and quotas; expiry does not retry. Attempt retention is distinct from
pending login limits and refuses before consuming consent or sending.
Workspace page/diff limits count raw bytes, not base64; the wire cap
still applies independently.

| welcome limit | default | meaning |
| --- | --- | --- |
| `confirmation_ttl_ms` | `60000` | Original prepare deadline; confirm does not extend it. |
| `confirmations_per_principal` | `4` | Outstanding nonces and grants combined. |
| `credential_mutations_per_minute` | `10` | Across every connection of the verified principal. |
| `config_mutations_per_minute` | `30` | Across every connection of the verified principal. |
| `login_starts_per_minute` | `3` | Native attempt starts per principal. |
| `pending_logins_per_principal` | `2` | Native attempts; admission releases mutation single-flight once recorded. |
| `pending_logins_host` | `3` | One per exact native account, at most three total. |
| `login_lifetime_ms` | `900000` | Earlier provider expiry wins. |
| `login_poll_ms` | `1000` | Minimum interval between attempt polls. |
| `secret_input_bytes` | `16384` | Decoded API-key/callback input, including whitespace. |
| `credential_request_bytes` | `65536` | Before secret decoding; narrower field limits also apply. |
| `max_request_bytes` | `278528` | Outer console bound; only template/profile writes may exceed 64 KiB. |
| `max_response_bytes` | `262144` | Account/configuration response bound, not the workspace byte-page encoding. |
| `max_definition_bytes` | `262144` | Retained source-file bound. |
| `page_rows` | `100` | Default and maximum; explicit limits must be 1 through 100. |
| `dependency_bytes` | `8388608` | Aggregate retained definition bytes and snapshot budget. |
| `dependency_definitions` | `512` | Scan entries, including rejected names. |
| `message_rate_per_second` | `20` | Principal-wide console envelope rate; Files applies its own narrower budget. |
| `message_burst` | `60` | Principal-wide envelope burst, not reset by reconnect. |
| `inflight_per_connection` | `2` | Pending reads per connection. |
| `inflight_per_principal` | `4` | Pending reads across a principal's connections. |
| `inflight_host` | `32` | Pending reads across the host. |
| `provider_reads_inflight_host` | `1` | Console allowance GET concurrency. |
| `provider_deadline_ms` | `5000` | Console provider read deadline. |
| `request_deadline_ms` | `10000` | Whole-request deadline, with late results dropped. |
| `usage_cache_ms` | `30000` | Exact-fenced console observation freshness. |
| `usage_reread_ms` | `30000` | Suggested explicit refresh interval, not automatic retry. |
| `cursor_ttl_ms` | `30000` | Immutable page-snapshot lifetime. |

| Terminal limit | Default |
| --- | --- |
| `chunk_bytes` | `16384` |
| `credit_bytes` | `65536` |
| `unsent_input_bytes` | `65536` |
| `ring_bytes` | `1048576` |
| `terminals_per_session` | `2` |
| `terminals_per_principal` | `4` |
| `terminals_host` | `16` |
| `input_bytes_per_second` | `65536` |
| `output_bytes_per_second` | `262144` |
| `principal_output_bytes_per_second` | `524288` |
| `scheduler_messages_per_second` | `12` |
| `scheduler_burst` | `12` |
| `scheduler_actions` | `32` |
| `input_coalesce_min_ms` | `50` |
| `input_coalesce_max_ms` | `100` |
| `idle_ms` | `900000` |
| `detach_ms` | `300000` |
| `namespace_ms` | `90000` |

### Host console applicability

Save returns etag and applicability for each changed field, separately
from Immediate/Epoch publication. No save implicitly binds, carries,
prompts, resumes or restarts. `new_session` includes explicit rebind,
not exact reopen; `next_attach` does not change a running turn.

| Key | Host applicability | Owning read rule |
| --- | --- | --- |
| `root.agent` | `new_session` | Genesis binding or explicit rebind. |
| `root.composition` | `new_session` | Genesis binding or explicit rebind. |
| `roster.working_set` | `new_session` | Epoch roster snapshot. |
| `orchestration.subagents` | `new_session` | Epoch catalog authority. |
| `orchestration.max_depth` | `new_session` | Epoch admission bounds. |
| `orchestration.max_children` | `new_session` | Epoch admission bounds. |
| `orchestration.max_nodes` | `new_session` | Epoch admission bounds. |
| `orchestration.workspace_idle_seconds` | `new_session` | Epoch workspace policy. |
| `orchestration.workspace_budget_mib` | `new_session` | Epoch workspace policy. |
| `orchestration.child_retention_days` | `new_session` | Epoch workspace policy; nonzero `runtime_store.child_retention_hours` supersedes this age. |
| `orchestration.child_retention_count` | `new_session` | Epoch workspace policy. |
| `orchestration.max_attempts` | `new_session` | Epoch admission bounds. |
| `orchestration.transient_resumes` | `new_session` | Epoch recovery bounds. |
| `orchestration.max_concurrent_requests_per_account` | `next_attach` | Attachment installs budgets for subsequently built agents; existing agents keep their slots. |
| `orchestration.require_review_evidence` | `new_session` | Epoch adoption policy. |
| `turn.auto_continue` | `immediate` | Live idle-root wake policy. |
| `turn.max_model_rounds` | `next_attach` | A running turn retains its admitted cap. |
| `jobs.foreground_seconds` | `new_session` | Stored construction/rebind budgets. |
| `jobs.max_runtime_hours` | `new_session` | Stored construction/rebind budgets. |
| `api.full_window` | `new_session` | Stored construction/rebind window. |
| `compaction.enabled` | `next_attach` | Attachment's captured HostConfig. |
| `runtime_store.max_sessions` | `host_restart` | Hard session count cap, without a reserve; CLI applies it on its next invocation. |
| `runtime_store.max_checkpoints` | `host_restart` | Aggregate cap; CLI applies it on its next invocation. |
| `runtime_store.max_objects` | `host_restart` | Aggregate cap; CLI applies it on its next invocation. |
| `runtime_store.max_object_bytes` | `host_restart` | Aggregate cap; CLI applies it on its next invocation. |
| `runtime_store.retire_finished_children` | `host_restart` | Enables new automatic retirement intents; pending intents still settle when their proofs hold. |
| `runtime_store.child_retention_hours` | `host_restart` | Overrides the epoch's retirement age for all attached trees, including existing ones. |
| `runtime_store.retire_requires_archive_receipt` | `host_restart` | Requires an exact verified archive receipt for new intents and pending retirement dispatch. |
| `skills.enabled` | `new_session` | Stored construction/rebind tools. |
| `telemetry.max_bytes` | `host_restart` | Per-home writer start; CLI per command. |
| `telemetry.max_age_days` | `host_restart` | Per-home writer start; CLI per command. |
| `host.resume_after_loss` | `next_attach` | Root attach/open and host start scan. |

The file setting `compaction.trigger_percent` is read at the next compaction
fence, including on existing sessions. The host checks for file changes and
refreshes its parsed policy off the async executor. An invalid live edit
retains the last valid read until the file is corrected.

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

### 3.4 `[tools.<name>]`

The closed table schema and route parameter mappings live in
`product_config/tool_sections` and the hosted tool adapters. Only a
template's tool list grants tools; absent tables use defaults. Explicit
domain/handle lists replace model values; allow/block are exclusive.
A nondefault option without route support refuses bind, never silently
widens it. Single-search routes retain their one-call limit; a provider
without a count parameter accepts only the default. Local fetch uses its
node's frozen limits on every route. Stored vocabulary remains readable
without today's login, enrollment or worker binary.

### 3.5 `[mcp_servers.<id>]`

A table grants nothing until a listing template binds. The id grammar is
unambiguous in `mcp__<id>__<tool>`. Require stdio command or HTTP URL;
reject cross-transport keys, literal credentials and overlapping literal
and secret names. HTTP authenticates only with a bearer or header secret;
`auth`, `oauth_*` and `resources` are unknown keys. The parser owns option
names and bounds. Duration bounds cover startup/listing and each call. Omitted optional fields do not perturb the canonical binding.
A reader without these keys refuses rather than ignoring them.

Placement is frozen: runner placement is stdio only, uses that node's
workspace and runner secret shelf (also for local runners), and never
moves host values. Host-placed stdio on a remote node uses a fresh private
cwd outside and not ancestral to home, not the remote workspace spelling.
Resolve named secrets at bind and spawn, not config load.

MCP edits preflight both global and current trusted-overlay results.
Global templates cannot depend on project-only tools; other projects are
not searched. Add/replace preserves file text outside changed fields and
the old table position/comments. Enable/disable changes only the effective
template's tool entries and preserves surrounding text. Remove refuses
dangling references; forced removal stages templates before config.
Writes preserve modes and follow a config symlink to its target; invalid
secret references are not echoed. Trusted projects replace whole named
tables, not fields, and grant real execution, not new secret shelves.

### 3.6 `[runners.<name>]`

Home-only transport selection: SSH uses `ssh` and `command` (alias and
absolute stable executable, not shell source, snapshot or option
injection); edge uses `edge_url`, `runner_public_key`,
`edge_key_file` and `edge_token_file`. The two shapes are exclusive.
The relay URL is WSS without userinfo, query or fragment; key and token
files are private, never inline or project-controlled. The parser owns
spelling bounds. Pairing pins the authenticated runner key and machine
identity in the private runner registry alongside the selected carrier;
older SSH pins remain SSH and cannot authorize edge traffic.
`local` needs no table and cannot be redefined. Pair/ps dial; doctor
only resolves. Creation, reopen, reconnect and upgrade probes use the
registry, but existing bindings use pinned machine identity, not reused
aliases. Confirmed pairing refreshes all aliases for that identity
together; they share one client.

### 3.7 `runner.toml`

Read `<home>/runner/runner.toml` at startup and recheck host admission on
bind. `hosts` accepts only lowercase hyphenated UUIDs; ordinary
`runner allow` changes only that key. An edge uplink requires an `edge`
table with `url`, `key_file` and `token_file` (same rules as above),
and admits only a host id with an explicitly pinned host public key in
`edge.host_keys`. `runner allow --edge-key` records that consent;
changing or removing it invalidates the old channel. Unknown keys refuse;
absence supplies no roots, so serve
refuses. Roots and optional carried-copy storage must be absolute and
cannot overlap the product home or each other (copies versus roots).
VCS uses those same roots; absent `copies` refuses incoming carried copies.

Use configured HOME/PATH or runner defaults, not host values. With no
`path`, connect probes a login shell once for up to five seconds in a
separate process group, killed on answer or deadline. There is no shell key.
`idle_exit_seconds` defaults to 300; idle requires no connection with active
work, live service or stream, job, orphan, unacknowledged answer or live
operator terminal. Starting,
closing and termination-unknown terminals count as live, even on the
home-local daemon. Explicit Lost is not cleanup proof. Chapter 04 §2.9
owns the retention, quota and terminal rules.

Discover effective roots/default/copies through paired `workspace.options`,
not SSH reads. Discovery is read-only, bounded, sorted, deduplicated and
explicit about truncation. Local bases are admitted recent workspace parents,
not `/` or launch cwd; embedders may supply a default and invalid recents
grant nothing. Git metadata and links remain inside admitted roots/bases
and outside home, without invoking Git or writing. Selection freshly
validates an absolute canonical UTF-8 directory on the runner; protection
checks precede existence.

## 4. `agents/<name>.toml`

An `openai-compat` template binds a non-empty model literal, omits
`effort`, and accepts only `direct` or `plakous-default` (which binds direct).

| field | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `account` | string | `(required)` | a provider kind: codex\|chatgpt\|grok\|supergrok\|xai-oauth\|claude\|openrouter\|openai\|openai-compat\|anthropic\|xai-api; a named account (codex/work) is a load error naming the template | Provider kind the copy runs on. The session holds the named account per kind (chapter 02 §4.4.1); a spawn binds the session's account for this kind. |
| `model` | string | `(required)` | non-empty; openai, anthropic and xai-api require an enrolled model at load; openai-compat binds a literal without discovery | Exact model id. |
| `effort` | string | `(unset)` | none\|low\|medium\|high\|xhigh\|max\|ultra; Codex offers low through max (never ultra); none is an explicit API effort, not an omitted one; openai, anthropic and xai-api require a level on the model's published ladder at load; openai-compat requires omission | Reasoning effort; on a subscription account a typo surfaces as a bind failure, not a load error. |
| `service_tier` | enum | (unset) | fast\|ultrafast; Codex kind only; the exact account and model must advertise the tier at bind | Request a named Codex processing tier. Omit for Standard. A child runs on its own template's tier, never its parent's. |
| `composition` | enum | `"plakous-default"` | direct\|plakous-default\|native-ptc\|js-ptc\|py-ptc; native-ptc is refused for openrouter, anthropic and xai-api, on openai it is valid only for a model enrolled as CodeModeOnly; openai-compat accepts only direct or plakous-default | How the model composes the product tools: direct calls one at a time, or a programmatic tool calling (PTC) cell. native-ptc is the provider's own PTC system (today only Codex Code Mode is enrolled); js-ptc and py-ptc are harness PTC on routes that admit them. plakous-default uses the versioned Plakous-recommended tool presentation for this provider/model; the resolved presentation is pinned for the session and does not select or substitute a model. |
| `protocol` | enum | `"auto"` | auto\|chat\|responses\|messages; anything but auto is OpenRouter-only | Wire protocol pin for an OpenRouter model whose family the gateway reports wrongly. |
| `description` | string | `""` | required and non-blank for a template named in [roster] working_set or in a spawns list | The spawn card a parent routes on: what this agent is for, in the parent's words. |
| `access` | enum | `"full"` | full\|read-execute | Edit ceiling: full includes file-edit tools; read-execute omits dedicated file-edit tools but permits shell commands. Neither is an OS sandbox. A spawn request above the ceiling is clipped, not refused. |
| `tools` | array of string | `[]` | web_search\|web_fetch\|x_search\|fetch_url\|image_gen\|mcp:<id>\|mcp:<id>/<tool>, none twice; each mcp:<id> names a [mcp_servers.<id>] table; a child gets exactly its own list, never its parent's | Optional tools enabled by name after the core tools; options come from config.toml [tools.<name>] and [mcp_servers.<id>]. Each is resolved against the route when a session or child binds, and a tool the route cannot serve refuses the bind. |
| `spawns` | array of string | `[]` | 0..=5 names, no duplicates, each a template file with a description | The templates a copy of this template may spawn; its own name is never on its menu. Empty is a leaf with no spawn_agent. The root spawns [roster] working_set instead; this list applies where the template runs as a child. |
| `may_adopt` | bool | `false` | requires spawns naming another template | Whether a copy may adopt a sealed candidate out of its own subtree. |
| `delegation` | enum | `"explicit"` | explicit\|proactive | Whether the model is told to delegate unprompted or only when asked. |
| `cost_tier` | integer | `(unset)` | 0..=255 | Static label a parent sees on the spawn card; never a measured cost. |
| `max_turns` | integer | `(unset)` | 1 or more | Turn budget for a copy of this template. |
| `on_mint` | string | `(unset)` | not validated at parse; runs in the copy's workspace | Command run once when a copy is minted, before its first turn. |
| `runner` | string | `(unset)` | `local` or a runner name; pairing and readiness checked at spawn | Default child placement when `spawn_agent` omits `runner`. Does not place a root. |
| `show_model` | bool | `false` | — | Put the model id on the spawn card next to the description. |
| `compaction.trigger_percent` | integer | `(unset)` | 1..=100 | Live lower-only compaction trigger, overriding the home value for this template. |
| `env` | table of string | `{}` | keys are not validated; values are strings | Environment for on_mint only; not passed to the copy's tool calls. |

`account` and `model` are required. Reject a non-integer or out-of-range
`compaction.trigger_percent` in either file. Use the `[compaction]` table
in both. The trigger does not enter the
frozen roster digest or require a new epoch. Enforce cross-field rules on load and
save. A self-only spawn list is a leaf, not adoption authority; cycles
respect depth and all reachable or unreferenced listed children still
need a valid template and description. Requested Fast maps to Priority;
the exact Codex model/account advertises the tier at bind, with no
substitution and no dependence on whether the node can spawn.
The hook's tree variables override same-named template env (chapter 03 §13).
Root-only `py-sdk` refuses in templates and requires a Direct-capable
single-agent core route without optional tools or topology, never chosen
by recommendation. Check tools in order; refuse duplicates and aggregate
MCP plus redundant individually named tools. The child uses its own
list, not a comparison to its parent's.

## 5. Named load and save errors

Identify the file and location/field; give migration hints for retired
syntax, never accept it. A project cannot clear root. User writes cannot
absorb project-owned keys/templates; project writes require trust and
save only the delta (do not create an empty override file).

Serialize home and project writers under the home publication lock; host
settings merge changed fields from their original view, other whole-file
writers are last-writer-wins. Validate the complete candidate before
publishing. Preserve comments, omitted defaults and edits to unrelated
keys. Root binding edits stage fresh exclusive templates and sync their
entries before atomic pointer replacement; staging failure leaves the
old binding active. Do not delete or rewrite unrelated templates.

Confirmed typed `config_patch`, `template_put` and `profile_put` each
publish one authorized file, never raw TOML or arbitrary paths. Recheck the
etag (content including comments and dependencies) and source bytes under
lock; stale means no write. External editors are not filesystem CAS.
Revisions are generation-local, not persisted counters. Only template_put
edits an existing body; preserve untouched fields and validate previously
valid profile refs. No rename/delete, unrepresentable names are read-only,
new names are exclusive, existing files use an owned no-follow directory.
Invalid results expose closed diagnostics, not raw user text.
After rename, failed parent sync means saved/durability uncertain, not
rollback. After admission, a lost worker/deadline means outcome unknown:
reread before a fresh confirmation.

## 6. Epoch and digest rule

Freeze root and the resolved epoch policy, roster and transitive working-set
closure. Digest canonical template contents in name order (root included),
then reached canonical tool/server tables, including implicit defaults.
Only a reached root has a roster card. Unreached tables and spelling-only
changes do not affect identity; omit absent tool_sections for an empty
closure of tables. Reopen uses frozen bytes, not live config. An explicit
Fork starts a separate tree; repair carry stays explicit, lease- and
identity-fenced and never auto-prompts.

Epoch saves require quiescent persisted trees; Immediate saves do not.
Home-only auto-continue is reread on change before interactive wake.

## 7. `plakd config` commands

`set` accepts dotted scalar keys only; invalid CLI values exit 2,
invalid input files exit 1. User (also `global`) is default; project needs
a trusted root. Trust/untrust address the canonical root; no root refuses.
Clear root with the empty string; working set accepts the TOML array or
comma/space shorthand only on the CLI. Show requires valid input and gives
resolved paths, trust, warnings and default/user/project provenance.
Edit opens raw user input even when parsing fails, preferring nonempty
VISUAL then EDITOR, with path passed separately; vi requires an interactive
terminal. Without either, refuse before creating home. Init and edit
create a commented defaults-following template only if absent.

## 8. Shipped presets

`bin/plakd/presets/` owns the embedded profiles. Each has a root, worker,
reviewer and researcher; only the root delegates by default. Reviewers use
`read-execute`: no dedicated file-edit tools, but no process sandbox.
Researcher tools use the route's enabled retrieval plus `fetch_url`
without per-tool overrides;
the card states its scope and the capability line names the tools.
The default roster is one level deep independently of the depth ceiling.

`docs/reference-config/` is the approved Codex preset annotated by the
product renderer; its examples leave tool/server options commented out.
These homes, the built-in profiles and `tests/fixtures/config-scenarios/`
must load offline as ordinary `PLAK_HOME` configurations; the
`product_config_fixtures` integration tests and plakd unit tests check them.
