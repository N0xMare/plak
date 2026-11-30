# Configuration reference

Code owns the schema and rendering: see `CONFIG_KEYS` and `CONFIG_SECTION_DOCS`
in `bin/plakd/src/product_config/keys.rs` and `TEMPLATE_FIELD_DOCS` in
`bin/plakd/src/product_config/templates.rs`. The pinned tables below match
code. Usage belongs in the [configuration guide](../user-guide/configuration.md).

## 1. Files and discovery

Console publication is closed and typed (§5), never raw TOML or an arbitrary
path. `template_put` and `profile_put` are explicit exceptions to file-authored
definitions; ordinary saves and `config_patch` cannot change template bodies.
Built-in profiles are read-only; user profiles contain only root and working set.

Host installation, same-user discovery, home-wide exclusion and explicit
auto-start follow chapter 02 §4.6 and chapter 04 §§4.6–4.7. They add no
configuration keys. Web install requires explicit absolute Unix socket and
UI paths, not TCP or development login. It pins the selected public home
and stable binary in the user unit; dry run performs no writes or manager
calls, identical reinstallation is a no-op, and edited, unrelated or symlinked
units are not overwritten. Linux reloads the user manager without enabling or
starting the unit; macOS prepares private logs and leaves loading to the operator.
Linux refuses a nonstandard resolved XDG unit path; HOME cannot contain `=` or
`:`. A missing or non-executable stable link only warns.

Bare `plakd` prints help. The stdio relay discovers the selected home, not the
client cwd, and never starts or embeds a host implicitly. Explicit auto-start
requires proven absence and no installed user service; ambiguous relative
`SYSTEMD_UNIT_PATH` entries refuse. The starter uses the resolved home as cwd
and passes only its fixed environment allowlist, not credential, proxy,
manager or product overrides; test builds add only isolated fixture inputs.
Discovery uses recent workspace parents, not the service cwd. Its private
bounded log and empty-service exit are specific to auto-start, not normal
foreground or unit hosts.

State identities and import compatibility follow [chapter 00](00-overview.md#persisted-versions);
client and runner wire versions match exactly and independently, without
negotiation. Retained job custody, terminal pins, cleanup and idle-exit rules
follow chapter 01 §8.4 and [chapter 04 §2.9](04-security-and-boundaries.md#29-runners),
not configuration. In particular, there is no native downgrade from retention
authority and a bare disconnect is not cleanup proof.

Accounts accept a canonical `vertical[/name]` reference. A named selection uses
only its own credential. Named aliases normalize before slot selection; bare
default templates keep their existing stored spelling. The vertical determines
model, effort, composition, skills and protocol behavior.
`max_concurrent_requests_per_account` is per local reference, not per upstream
identity: sibling slots never borrow request budgets, even when their upstream
limits are shared.

Build capabilities are not configuration keys. Product account, composition
and tool capabilities are built in; runtime admission still checks the
selected bindings. MCP server definitions alone enable no tools. Admission
does not substitute a composition. Doctor scans all templates for its config
verdict.

The online backup step budget is a positive integer command/environment
override, not a config key; invalid values exit 2 (chapter 02 §2).

`PLAK_HOME` MUST be absolute when set and defaults to `$HOME/.plak`. The
home holds `config.toml` and `agents/<name>.toml`; credentials and named secrets
stay separate (chapter 04 §3.1). `config init` reports the path and only
creates a defaults-following commented template if absent.

Product config publications, including project-scoped settings and MCP edits,
serialize on the home's `config.lock` sidecar. The lock is held through the
atomic rename and parent-directory sync and is released when the publication
completes (or by process exit).
Host settings writers re-read the home baseline under that lock and merge
only product fields changed from their original view. Other whole-config
writers remain last-writer-wins for product fields. Raw external editor writes
do not participate in this advisory lock.

**Project roots.** Launching below a directory that carries `.plak/config.toml`
or `.plak/agents/` resolves that directory as the *project root*: the nearest
ancestor wins, `.plak` must be a real directory (a symlink or plain file is
ignored), an empty `.plak` is ignored, and `$PLAK_HOME` itself is never a
project. Launch discovery likewise skips the default home `$HOME/.plak` when
`PLAK_HOME` points elsewhere: it is a product home, not the project of
everything below `$HOME`. Only `config.toml` and `agents/` participate; sessions, secrets,
databases, logs, telemetry and cache always live under `$PLAK_HOME`.
Imports and attached maintainer actions use the same ancestor discovery from
the recorded workspace, not the invoking shell's cwd or the literal workspace
directory as a project root.

**Trust gate.** A discovered project applies nothing until it is trusted.
`plakd config trust` records the canonical project root in
`$PLAK_HOME/trusted-projects.toml` — a non-secret global file published
atomically -- and `plakd config untrust` removes it. A missing or malformed
registry trusts nothing. An untrusted project's configuration is skipped
entirely: the load still succeeds on the global files and reports the blocked
source as a warning.

**Merge semantics.** Validate the global file on its own first:
`root.agent` and `working_set` must resolve to global templates there. A
trusted project overrides only the values it supplies; it cannot supply
a home-scoped value. This includes orchestration, auto-continue, the
MCP client metadata URL, host, runner, runtime-store, web and gateway
controls. Home-scoped entries still parse and validate but warn and
retain user/default provenance. The field matrix is owned by
`bin/plakd/src/product_config/keys.rs` and `forward.rs`.

When deciding whether to announce a hosted session for reload requests, the
service reuses its last `host.reload_requests` decision while the source
metadata is unchanged, for at most three minutes. Changed sources and expired
decisions go through the usual full load and validation. An I/O error does not
leave a cached decision.

A project-scope `config set orchestration.*` fails with a hint
to use `--scope user`. A
trusted `project/.plak/agents/<name>.toml` replaces the whole global template
of that name or adds a project-only one. References the *project* config
makes resolve against the merged set, so a project `root.agent` may name a
global template or a project one — but a name the merged set does not have is
the same load error as always.

**Template discovery order.** Every `*.toml` under `$PLAK_HOME/agents` is read
first, then every `*.toml` under `<project>/.plak/agents` when a trusted
project root is resolved. A project file of the same stem **wins**: it
replaces the user's template for that name. Files whose stem begins with `.`
and files without a `.toml` extension are skipped. **The file stem is the
template's name**; a stem that is not `[a-z][a-z0-9-]{0,31}`, or that collides
with a reserved name, is a load error naming the file.

A template is authored in its file. `plakd config set` never writes a template
body; `agent.<name>.<field>` is refused with *templates are file-authored;
edit ~/.plak/agents/<name>.toml*. The one exception is `plakd mcp enable` and
`plakd mcp disable` (and `plakd mcp remove --force`, which disables first): they
rewrite only the `tools` array of the one template file the name resolves to
(the project's when a trusted project supplies it), adding or removing
`mcp:<id>` or `mcp:<id>/<tool>` entries, keeping every other line and the
comments beside the remaining entries, and validating the result as both
layers would load it (§3.5) before publishing it. A session that
already exists keeps the tools it froze; new sessions pick the change up.
A user profile is `~/.plak/profiles/<name>.toml` with exactly two keys,
`root = "<template>"` and `working_set = ["<template>", ...]` (at least one
name, every entry a string); any other key, a wrong type, a missing template,
or a stem that is a built-in's name (`codex-default`, `claude-default`,
`grok-default`, `multi-default`) leaves that file out of the list with a line saying why.
Profile switch/fork and binding-repair operations are explicit. A profile is
per session: `[root] agent` and `[roster] working_set` select defaults for new
sessions, not an existing session's binding. Publishing host defaults uses the
confirmed etag path or explicit file/CLI edits. Remote Use now binds only its
session; it never publishes a home default as a side effect. An existing
session retains its frozen epoch until an explicit profile transition.

## 2. Grammar

`config.toml` and `agents/*.toml` accept TOML syntax but only the closed
schema in §§3–4. The declared TOML type is exact; a boolean is `true` or
`false`. Syntax and duplicate keys/tables, unknown sections/keys, wrong types
and invalid semantic values all refuse the command. A load error identifies
its source file and location; known obsolete names give a migration hint (§5).
No fallback reader skips invalid input.

Session policy and live topology admission distinguish admitted, disabled, and
unreadable configuration. Unreadable configuration refuses creation or a fresh
recompile with its named error; it never becomes a topology-disabled session.
Import checks the document's workspace configuration before creating a successor.

The bare account spelling `xai` is refused as ambiguous: use `grok` for
SuperGrok OAuth or `xai-api` for an API key. Other unambiguous aliases remain.

The hosted capability registry owns route identity aliases and catalog-policy
metadata; plakd's registry adds product presentation, doctor probes and bundled
profiles. Those registries add no configuration keys and do not change account,
model, composition or protocol admission. The template-account membership and
no-native-protocol vocabularies stay complete and ungated, as do serialized
session binding enums. Recommendation aliases are presentation policy, never
authority to admit an otherwise unknown or ambiguous account.

Deleting a key restores its default. Deleting `config.toml` restores every
default. `plakd config show` prints the resolved file with its path; secrets are
never in it.

## 3. `config.toml`

`web.credentials_write` and `web.config_write` default off and each
requires its matching read switch. Neither console can edit `[web]`.
Verified same-user socket writes do not need web switches but have the same
validation, consent and quota requirements. Wire features require their
introducing protocol.

A session-binding problem never edits configuration. An invalid stored
account/model selection is refused with the remedy
`plakd config set root.agent <template>`; the configured pointer and file bytes
remain unchanged. Only explicit configuration actions (including Settings and
profile application) publish configuration changes; an incomplete bind cannot
silently clear `[root] agent`.

The scalar sections and their render order are pinned below. The only named
table families are §§3.4–3.6. They are file-authored, not `config set` keys;
scalar saves preserve them and `config show` renders tool/server tables after
the keys. Runner aliases cover creation, reopen, reconnect and pre-stop
reopen probes; pair and ps dial, while doctor inspects SSH without connecting.

`[host]`, `[runners.<name>]` and `[web]` are home-scoped (§1). Only a host
serving `--web` uses `web.allow` and `web.origin`. Fresh init/save comments out
unset host/web headers; an unrelated save does not add them, and clearing
their last key removes the empty table. Doctor reports present host, runner
and web tables even when empty, as well as their configured keys, including
in a trusted project.

`[runtime_store]` is home-scoped and applies to the current runtime database.
A trusted project may not change it. The serving host captures the caps when
it opens the home; restart it after editing them. Standalone commands,
including `status` and `doctor`, read the home file for the current invocation
and therefore show the new policy even before that restart. These limits
count retained objects, not physical space, and changing them does not prune.
When the store can be read, `config set` refuses a cap whose settlement
threshold is at or below retained usage and names the minimum cap that keeps
settlement headroom. It accepts with a warning if only the ordinary threshold
is at or below usage. The session count has no reserve; its cap blocks new
sessions, not publication to existing ones. A hand edit can bypass this
check: doctor and host startup report the condition, but do not rewrite the
file. At or above a hard aggregate cap all three classes stop growing at once;
settlement and recovery publication that require growth stop until the cap is
raised or enough data is reclaimed (spec 01 §5).

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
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
| `jobs.foreground_seconds` | integer | `30` | 1..=600 | Default process foreground budget before promotion. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `jobs.max_runtime_hours` | integer | `10` | 1..=24 | Hard runtime cap per background process. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `api.full_window` | bool | `false` | true or false | Admit direct API sessions (openai, anthropic, xai-api) under the model's full input window instead of the provider's price threshold. Bound at session construction and rebind; exact reopen keeps the stored value. |
| `host.reload_requests` | bool | `false` | true or false; home-scoped | Permit this user's own processes to request a hosted-session reload (plakd session reload <session> --expect-binary <id>). The serving host records the outcome and points to the operator-managed host restart; replacing a client does not upgrade its sessions. |
| `compaction.enabled` | bool | `true` | — | Automatic transcript compaction when a session approaches its context bound. |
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
| `mcp.client_id_metadata_url` | string | `(unset)` | `https://` URL with a path, no query or fragment; home-scoped | The OAuth Client ID Metadata Document that identifies Plak to an MCP authorization server that supports one (spec 01 §8.5). Unset disables that registration path; the document lists the redirect URI `http://127.0.0.1/callback`, which a server matches on any port. Takes effect at the next `plakd mcp login`. |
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

The web listener and its capability switches come from one startup read of
the home's `config.toml`, not the current project's effective configuration.
`files_read` and `terminal` can each be enabled alone; neither requires an
account or configuration capability. When any console capability is enabled,
a served UI must satisfy the enforced CSP in chapter 04 §2.10. A terminal UI
can include `'wasm-unsafe-eval'` in its script policy only with `web.terminal`
enabled. Use a compliant build or omit `--ui` for a headless endpoint.
`SIGUSR1` reloads UI files and CSP, not the home switches.

Upgrade service preflight also validates the home configuration and user
templates required by host startup.

On Linux, the socket written by `plakd host install` is
`/run/user/<uid>/plak/gateway.sock`, matching systemd's `%t` regardless of
the installer's environment.

`<home>/gateway.toml` is the gateway service file, not a key in this table.
It has no key directory: the service reads API keys from the home `secrets/`
directory, the same files the host reads. Its `state_root`, when set, must be
the host state home byte for byte (chapter 02 §2.3); `plakd gateway serve`
refuses any other path.

Gateway inflight capacity cannot exceed the summed enabled-listener caps;
larger values warn and clamp, and individual listeners can return busy first.

Workspace inspection uses fixed limits, not config or account settings;
`console.workspace_limits` advertises them. Changes bounds its runner
execution/wire independently from the smaller client projection, which
reports omissions; escaped bytes count internally. Inspection does not
change session bindings.

Telemetry retention covers terminal facts and diagnostics. Console subtotals
come from retained data; unproved whole-home coverage gives `complete:false`
even for empty windows. Null means unknown and unavailable stores are
reported explicitly. Recording and loss evidence are best effort, not
admission evidence. Proven coverage can change the flag without a new schema.
Allowance reuse is one-way from exact-fenced legacy reads, which stay fresh
with separate session aging. Provider reads have a shorter deadline inside
the console deadline.

OpenRouter input admission uses discovered context less reserved output and
eligible endpoint limits, with no fixed input ceiling or implicit cost cap.
`api.full_window` applies only to the named direct API routes.

### 3.1 Bounds are closed ranges

A configured foreground budget is not a kill timer. Both `[jobs]` values are
rendered numerically in every route's process tool descriptions, including
nested Code Mode, JavaScript and Python presentations. Exact descriptor
reconstruction uses the stored construction values, never a fresh config read.
Config changes apply to new sessions and explicit rebind. On resume, plakd reads
these bounds from the exact stored runtime facts before
compiling tools or composition attachments. Editing `[jobs]` does not change
an existing session's bounds or descriptions; invalid stored facts refuse
resume rather than falling back to today's policy.
Explicit process-start
observation hints on every route clamp to 0..600 seconds (first observation at
least 250 ms), independently of `[jobs].foreground_seconds`. Empty Codex
`write_stdin` polls first use 5..300 seconds. When completion notices are
earned, consecutive quiet repeats hold up to 900 seconds, interruptible by
output, exit, steer, another own promoted job's terminal or a host notice
(chapter 01 §8.5). Without notices every poll retains 5..300 seconds.
Nonempty writes use 250 ms..30 seconds.
Grok output awaits, pi `wait` and Claude blocking output waits cap at one hour.
JSONL `background` is a one-shot action, not configuration or a future-call default.

The four `[orchestration]` bounds — `max_depth`, `max_children`, `max_nodes`,
`max_attempts` — take exactly `1..=` the built-in ceiling (4, 64, 65, 256). A
value outside the range is a load error naming the key and its ceiling, and
`plakd config set` refuses it the same way; nothing is clamped at load or set.
The epoch finalize clamps in `OrchestrationSnapshot::from_config` remain as
defense in depth for values that arrive already resolved. Raising a ceiling
requires a change to this chapter and a code change, never a config edit.

`max_concurrent_requests_per_account` takes `1..=64` the same way. It is
home-scoped like the other `[orchestration]` keys but is not epoch state: it
sizes the process-wide per-account request budgets when plakd launches
(chapter 03 §10.4), so an edit applies to the next launch, never to a running
tree, and does not roll the epoch digest.

The workspace writer mode is fixed at `single_lease` and the Code Mode cell
spawn budget is fixed at 8; neither is a config key any more, and a file that
still carries `occupancy` or `max_agents_per_cell` gets the named removal
error in §5.

### Console limits

Client protocol 9 adds `console.terminal` and `console.terminal_limits`. Socket
peers are trusted independently; web terminal authority is default-off and captured
at startup. Terminal DTOs cannot edit this switch. Matching runner protocol 9 is
required; no automatic install or cross-version negotiation occurs.

The console welcome advertises these enforced defaults (byte counts are
encoded bytes; durations are milliseconds). They are product limits, not
additional configuration keys. Capability denial happens before work;
capacity and rate refusals do not open a session or close the connection.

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

Terminal welcome bounds count decoded bytes, not base64 characters. The client
shares one scheduler across all console operations: 12 messages/s, burst 12,
32 pending actions, latest-only resize, round-robin input, adaptive 50–100 ms
coalescing and one batched grant per 64 KiB consumed. At most 64 KiB unsent input
per terminal; backpressure never truncates keyboard bytes. The host enforces its
independent console and stream budgets even for unscheduled clients.
The host retains at most 32 stream records and 16 pending events per stream;
outstanding output credit still caps raw queued data at 64 KiB per terminal.
Principal output-rate records cap at 1,024 and retain consumed budgets across
disconnect until replenished; reconnect cannot mint a new burst.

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

The process-local login table also has a host-wide cap of 128 attempt records,
including settled attempts retained for terminal polling until their original
15-minute expiry (or owner disconnect). At capacity a new login is rate-limited
before its grant is consumed or any provider I/O starts; it may be retried with
fresh consent after a record expires. This retention cap is separate from the
three pending attempts host-wide and two per principal, and is not configurable.

Workspace limits describe raw page/diff bytes before base64 encoding; their
responses may exceed the home-console response bound by that encoding overhead.
The common wire line bound remains 16 MiB.

Admission refusals preserve one-shot consent and do not charge credential,
config or login-start quotas. A pending native login is governed by attempt
quotas, not a 15-minute principal-wide mutation lock.

Diagnostics retain at most 32 entries, each with at most 512 encoded message
bytes. At most 32 page snapshots share the host's 8 MiB snapshot budget.
Legacy per-session usage reads keep their own fresh-read and 60 s aging law;
the console may consume their observations, never the reverse.

### Host console applicability

Saved writes return an etag and applicability per changed field. Existing
epochs and their frozen child rosters never change in place. Config epoch
settings retain the CLI's all-persisted-trees quiescence fence; immediate
settings retain their existing reread path. No save automatically rebinds,
carries, resumes, prompts or restarts the host. Private clients explicitly
choose the existing session Switch/Fork/Use-now workflow when needed.

This home-only projection is distinct from `ConfigScope`'s
Immediate/Epoch publication rule. `new_session` includes construction on a
new session or an explicit rebind; exact reopen keeps construction-bound
stored values. `next_attach` does not change a running turn. Telemetry limits
are loaded when the per-home writer starts (`telemetry_sink::open_product_telemetry`);
the host therefore needs a restart, and another producer needs a new writer
or process. Explicit CLI `telemetry status` and `telemetry prune` instead read
them on each command. Compaction is captured in `HostConfig` by
`commands::host_config` on attach, not reread by each compaction check.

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

Welcome advertises the same immutable limits admission enforces. Capacity
and rate refusals keep the connection open. Expiry is `deadline_exceeded`
and does not retry; session traffic has a separate transport budget.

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

Options for an optional tool a template lists. A table enables nothing: only a
template's `tools` list does, and a listed tool whose table is absent runs on
the defaults below. `<name>` is one of the three tools that take options; any
other name is an unknown section.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `tools.fetch_url.max_bytes` | integer | `2097152` | 1..=8388608 | Response body cap before conversion, in bytes. |
| `tools.fetch_url.timeout_seconds` | integer | `30` | 1..=120 | Whole fetch including redirects, in seconds. |
| `tools.web_search.max_uses` | integer | `5` | 1..=20 | Searches one call may run. |
| `tools.web_search.allowed_domains` | array of string | `[]` | at most 10 domain names, none twice; exclusive with blocked_domains | Search only these domains. |
| `tools.web_search.blocked_domains` | array of string | `[]` | at most 10 domain names, none twice; exclusive with allowed_domains | Never search these domains. |
| `tools.x_search.allowed_x_handles` | array of string | `[]` | at most 20 handles of 1 to 15 letters, digits or `_`, without `@` | Search only posts from these X handles; empty is every handle. |

Local `fetch_url` is available on every product route. It uses the selected
node's frozen fetch bounds, which remain readable for show/log/export.

All product routes and evaluators are built in (chapter 06 §4). An exact
account, model and composition still have to pass admission; a refusal
never selects another account or evaluator. Stored binding validation checks
the frozen vocabulary, not today's model enrollment. Read-only session
show/log/export does not require credentials or a worker sidecar.

A set `allowed_domains`, `blocked_domains` or `allowed_x_handles` replaces
the list the model passes on a call. Each option travels in the route
provider's own parameter, and a bind on a route whose provider has none
refuses with `[tools.web_search] <option> is not available on <route>;
remedy: ...`:

| route | `allowed_domains` | `blocked_domains` | `max_uses` other than 5 |
| --- | --- | --- | --- |
| claude, anthropic | web search tool `allowed_domains` | `blocked_domains` | tool `max_uses` |
| codex | `search_query` `domains` | refused | honored: one search per call |
| openai | `filters.allowed_domains` | refused | refused |
| grok, xai-api | `allowed_domains` | `excluded_domains` | refused |
| openrouter | `web` plugin `include_domains` | `exclude_domains` | honored: one search per call |

`allowed_x_handles` is the `x_search` tool's `allowed_x_handles` on grok and
xai-api, the only routes that serve X search.
On openai, grok and xai-api the provider has no search count limit, so the
default `max_uses` bounds nothing there; only an unset (default) value binds.

### 3.5 `[mcp_servers.<id>]`

One MCP server a template may name as `mcp:<id>` or `mcp:<id>/<tool>`. `<id>`
matches `[a-z][a-z0-9]{0,15}(_[a-z0-9]+)*` within 32 bytes, so the exposed
`mcp__<id>__<tool>` name splits back unambiguously. A table configures how to
reach the server; it starts nothing until a template that lists it binds.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `transport` | string | `(required)` | stdio\|http | How the server is reached. |
| `command` | string | `(required for stdio)` | non-empty; stdio only | argv[0], resolved on the captured PATH at spawn to the first executable file of that name (a non-executable file earlier on PATH is skipped, as execvp does). |
| `args` | array of string | `[]` | stdio only | The rest of argv. |
| `env` | table of string | `{}` | keys `[A-Za-z_][A-Za-z0-9_]*`; stdio only | Literal, non-secret environment. |
| `secret_env` | table of string | `{}` | keys as `env`, none also in `env`; values are secret names; stdio only | Environment variables whose values are named secrets. |
| `url` | string | `(required for http)` | `https://`, or `http://` only to `127.0.0.1` or `[::1]`; no credentials or fragment; http only | The streamable HTTP endpoint. |
| `bearer_secret` | string | `(unset)` | a secret name; http only | Sent as `Authorization: Bearer <secret>`. |
| `headers` | table of string | `{}` | header names; never `Authorization` or `Proxy-Authorization`; no control characters; http only | Literal, non-secret headers. |
| `secret_headers` | table of string | `{}` | header names, none also in `headers` (case-insensitive), no `Authorization` beside `bearer_secret`; values are secret names; http only | Headers whose values are named secrets. |
| `auth` | string | `(unset)` | `oauth`; http only; not with `bearer_secret` | Authenticate with the server's OAuth authorization server through a `plakd mcp login <id>` login instead of a static bearer secret. |
| `oauth_issuer` | string | `(unset)` | `https://` URL (or `http://` to a loopback literal when `url` is one), no query or fragment; requires `auth = "oauth"` | The authorization server to use; it must be one the server's resource metadata lists. Required with `oauth_client_id`. |
| `oauth_client_id` | string | `(unset)` | 1 to 255 bytes of visible ASCII; requires `oauth_issuer` | A client registered with that authorization server in advance; without it plakd uses a Client ID Metadata Document (when `mcp.client_id_metadata_url` is set and the server supports one) or dynamic registration. |
| `oauth_client_secret` | string | `(unset)` | a secret name; requires `oauth_client_id` | The pre-registered client's secret, sent only to that issuer's token and revocation endpoints. |
| `oauth_callback_port` | integer | `(ephemeral)` | 1024..=65535; requires `auth = "oauth"` | Fixed loopback port of the login callback `http://127.0.0.1:<port>/callback`, for a client registered with that exact redirect. |
| `tools` | array of string | `(every listed tool)` | MCP tool names, 1 to 128 bytes without whitespace, none twice | Server-level allowlist; `mcp:<id>` means exactly these. |
| `resources` | bool | `false` | either transport | Give templates that list the server its `mcp__<id>__read_resource` tool (spec 01 §8.5); the server must advertise resources. Without it a server's resources never reach a model. |
| `placement` | string | `(unset)` | host\|runner; `runner` needs `transport = "stdio"`; unset is host | Where the server's process runs: on the host beside the agent, or on the node's runner. A runner-placed server runs on the node's explicitly selected runner, as that runner's user, in the workspace as the runner names it, with its `secret_env` names resolved there from the runner's own secrets (`plakd runner secret set`); no host secret value crosses. For a local node the host is the node's runner: the server runs here and its `secret_env` names resolve from this home's runner secrets, never its named secrets. A session freezes the placement each server ran under in its MCP tool records. |
| `startup_seconds` | integer | `20` | 1..=120 | Budget to start the server and list its tools. |
| `call_seconds` | integer | `120` | 1..=3600 | Hard per-call ceiling; progress does not extend it. |

Release-note compatibility notice: configuration using `[mcp]`, `auth`,
`oauth_*` or `resources` does not load in earlier builds (unknown sections or
keys). This is configuration forward-incompatibility,
independent of session export/import.

A key of the other transport is a load error, and so is an `oauth_*` key
without `auth = "oauth"` or `auth` beside `bearer_secret`. The canonical
rendering a session freezes spells out `auth`, the `oauth_*` keys and
`resources` only when they are set, so a table without them renders, freezes
and digests exactly as before they existed; `placement` is spelled the same
way. Secrets are never values in
TOML: a secret name matches `[a-z][a-z0-9-]{0,31}` and resolves from the home
(spec 04 §3.1) when the server is started, from the runner's secrets for a
server placed on a runner; whether it exists is a bind check (for a server on
a selected runner, the runner's spawn check), not a load check. `plakd mcp add` writes a table into the home or (with
`--scope project`) the trusted project's `config.toml` in place, keeping the
rest of the file and spelling out only the keys given; `--replace` keeps the
old table's place and comments. Every `plakd mcp` edit (`add`, `remove`,
`enable`, `disable`) is checked before any file is written against both layers
it leaves: the home alone, as every load outside a project reads it, and the
home with the current trusted project over it. A home template therefore
cannot list a server or a tool only the project serves. `remove` refuses while
a template file would be left naming what its layer no longer serves;
`--force` removes those entries, checks the config and every template file
together, then writes the templates and then the config. Only the home's
templates and the current trusted project's templates are checked: a
template of another project that lists the server is not visible and is left
as it is. A secret reference given to `plakd mcp add` that is not a secret
name is refused without repeating it. A written file keeps its permissions,
and a symlinked `config.toml` is written at its target. A trusted project may add an `[mcp_servers.<id>]` or
`[tools.<name>]` table or replace one of the home's by name, whole (a stdio
server is a host-authority command, like `on_mint`); its secrets still resolve
only from the home.

### 3.6 `[runners.<name>]`

One machine a host may run a node's tools on, reached over ssh as
`ssh <strict options> -- <ssh> <command> runner connect --stdio` (chapter 04 §2.9).
`<name>` matches `[a-z][a-z0-9-]{0,31}` and is never `local`, the name of the
host's own runner, which needs no table. Home-scoped. `plakd runner pair <name>`
and `plakd runner ps <name>` dial it. Saved sessions resolve pinned identity,
never a reused alias. Aliases of one identity share one client. A successful
confirmation refreshes the root pins of every configured alias for that identity
under the same home admission lock, including aliases not used for the dial.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `ssh` | string | `(required)` | 1 to 255 visible ASCII bytes, no whitespace, not starting with `-` | The ssh destination: a `~/.ssh/config` alias or `[user@]host`. |

| `command` | string | `(required)` | absolute path, only `[A-Za-z0-9/._+-]`, no `.` or `..` components | Remote stable-install-link executable, never shell source or a snapshot path. Missing keys require setting the remote stable link before pairing/dialing. |

Any other key is a load error. The runner's own roots, PATH and HOME live in
its `runner.toml` on that machine, not here (§3.7).

### 3.7 `runner.toml`

The runner home's configuration on a runner machine, `<home>/runner/runner.toml`
(chapter 02 §2.1). It is read when the daemon starts, again at every host bind
for `hosts`, and by `plakd runner allow`, which edits `hosts` in place and keeps
the rest of the file as written. A missing file is the empty configuration,
with which `plakd runner serve` refuses to start. Any other key is a load error.

| key | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `roots` | array of strings | `[]` | absolute paths; at least one to serve; none inside or around the product home | The workspace roots a host may name. A requested workspace, the first root's default one included, is served only when it resolves under one of them and neither lies inside nor contains the runner machine's product home (`PLAK_HOME`, with the runner home and every secret and credential in it); `plakd runner serve` refuses to start with a root inside or around it, or one that is not absolute. The tree's version control answers under the same roots and `copies`, outside the product home. Consent, not containment (chapter 04 section 2.9). |
| `copies` | string | `(unset)` | absolute path; not inside or around the product home or any root | Where copies carried from another runner are kept, one mirror repository per runner and tree (`<copies>/<runner id>/<tree id>`, chapter 03 §14). The tree's version control also answers under it. Unset, this runner takes no copies from other runners. |
| `path` | string | `(unset)` | | The `PATH` the daemon and its processes start with. Unset, a login shell (`$SHELL -l`) is asked once, bounded at 5 s, when `connect` starts the daemon: it runs in a process group of its own, which is killed once it answered or at the deadline, so a startup file that leaves a job in the background neither delays the answer nor outlives it. |
| `home` | string | `(unset)` | | The `HOME` the daemon and its processes start with. Unset, the user's. |
| `hosts` | array of strings | `[]` | lowercase uuids | The host identities that may bind (`plakd runner allow`). |
| `idle_exit_seconds` | integer | `300` | | How long the daemon stays up with no connection, job, orphan, service, live operator terminal or unacknowledged answer before it exits. Starting, closing and termination-unknown operator terminals count as live work, including on the home-local daemon. |

Operator terminal limits are fixed policy, not new configuration keys: two live
terminals/session, four/principal, sixteen/host and thirty-two/runner, counting
reservations and unresolved cleanup. Session/principal/host limits are enforced
host-wide across runners as well as by each runner. New confirmed opens are limited
to six per authenticated principal in a rolling minute; lookup-only retries do not
count. This is fixed policy, not a configurable key; exhaustion returns proven-no-effect
terminal_backpressure with a required nullable retry_after_ms; timed open-rate
refusals report the remaining rolling-window time in milliseconds, rounded up.
Other backpressure has null when no estimate exists. Host completed receipts collect to eight per principal namespace,
with at most 4,096 replay fences; namespace exhaustion never refuses inventory import
or runner binding. Independent runner and namespace operation locks isolate stalls,
and periodic same-instance renewal does not invalidate a controller. Input idle expires after 15 awake minutes,
detach after five awake minutes, and a host-generation namespace after 90 awake
seconds without renewal. Output, resize and credits do not refresh input idle.
The shell comes from the runner account, never a `runner.toml` shell setting.
The curated SHELL value names that validated shell. Eight unattached completed
receipts remain per namespace; at most 4,096 compact evicted-id fences prevent
forgotten-id respawn. Closed namespaces are collected only after all pins end;
compact closed/superseded fences retain at most 4,096 facts across at most 128
home/state scopes. Exhaustion refuses new reservations/generations, never forgets
a fence. Explicitly acknowledged `lost` terminals no longer block daemon idle exit.
An unreachable same-instance host pin can be explicitly acknowledged after 90 awake
seconds of observed continuous unbound state, or proven removal of a nonlocal runner
id from home configuration. Rebinding resets the interval. This is a Lost receipt,
not cleanup proof; renewed same-instance inventory restores any live pin and hold.

Effective roots, first-root default and copies support come from paired
`workspace.options`, never ssh-reading configuration. `workspace.discover` is
read-only: depth at most two, at most 200 sorted distinct checkouts, a five-second
cache, bounded directory entries/metadata reads/deadline, and explicit truncation.
The host supplies no launch-directory default. Local discovery bases are admitted
recent-workspace parents, never `/`; an embedder may additionally supply an explicit
default. Invalid implicit recents are omitted, not discovery scope or startup
authority. This does not narrow local admission. Metadata is `{name, head, commit}` with tagged HEAD
`branch{name}`, `detached`, `unborn{name}` or `unavailable`. Gitdir, commondir and
metadata symlinks must stay inside the admitted roots/bases and outside the product
home. No Git executable, hooks, helpers, fetches or working-copy writes run.
Selection freshly validates UTF-8 absolute canonical directory spelling on its
runner; containment/protected-home checks precede existence checks.

Host-placed stdio MCP for a nonlocal node uses a fresh empty private 0700 cwd per
service run, outside and not an ancestor of the product home, never `$HOME` or a
same-spelled remote workspace. Runner placement uses the frozen node runner’s
workspace and secrets; local host placement retains its local workspace.

## 4. `agents/<name>.toml`

One flat object plus an optional `[env]` table. The file stem is the name.

| field | type | default | constraint | meaning |
| --- | --- | --- | --- | --- |
| `account` | string | `(required)` | a provider kind: codex\|chatgpt\|grok\|supergrok\|xai-oauth\|claude\|openrouter\|openai\|anthropic\|xai-api; a named account (codex/work) is a load error naming the template | Provider kind the copy runs on. The session holds the named account per kind (chapter 02 §4.4.1); a spawn binds the session's account for this kind. |
| `model` | string | `(required)` | non-empty; a direct API account must name an enrolled model, checked at load; every other account is checked at bind | Exact model id. |
| `effort` | string | `(unset)` | none\|low\|medium\|high\|xhigh\|max\|ultra; Codex offers low through max (never ultra); none is an explicit API effort, not an omitted one; a direct API account requires a level on the model's published ladder, checked at load; every other account is checked at bind | Reasoning effort; on a subscription account a typo surfaces as a bind failure, not a load error. |
| `service_tier` | enum | (unset) | fast\|ultrafast; Codex kind only; the exact account and model must advertise the tier at bind | Request a named Codex processing tier. Omit for Standard. A child runs on its own template's tier, never its parent's. |
| `composition` | enum | `"plakous-default"` | direct\|plakous-default\|native-ptc\|js-ptc\|py-ptc; native-ptc is refused for openrouter, anthropic and xai-api, and on openai is valid only for a model enrolled as CodeModeOnly | How the model composes the product tools: direct calls one at a time, or a programmatic tool calling (PTC) cell. native-ptc is the provider's own PTC system (today only Codex Code Mode is enrolled); js-ptc and py-ptc are harness PTC on every account. plakous-default uses the versioned Plakous-recommended tool presentation for this provider/model; the resolved presentation is pinned for the session and does not select or substitute a model. |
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
| `env` | table of string | `{}` | keys are not validated; values are strings | Environment for on_mint only; not passed to the copy's tool calls. |

`account` and `model` are required; every other field has a default. `on_mint`
is the only free string with no check at all. On a subscription account an
`effort` typo surfaces as a bind failure against the catalog, not as a load
error; on a direct API account both `effort` and `model` are checked when the
file is read. The file stem alone is the template's name; there is no `name`
key.

The hook receives tree-supplied `PLAK_LAUNCH_CHECKOUT`, `PLAK_PARENT_PATH`, and
`PLAK_COPY_ID` values, overriding same-named `[env]` entries. Chapter 03 §13
defines their meanings and the hook's cleared-environment lifecycle.

Cross-field rules, all checked at load and again before any save:

- `may_adopt` requires `spawns` naming another template. A list of only this
  template is still a leaf, because a node's menu excludes itself, and a leaf
  cannot adopt into its own copy.
- `spawns` names at most 5 templates, none twice. Every name MUST be a template
  file, and every template a `spawns` list names MUST carry a non-blank
  `description`, whether or not the working set reaches it. A list may name the
  template itself or close a cycle; a node's menu never carries its own
  template, and the depth bounds end a cycle.
- `service_tier = "fast"` requests the Codex subscription's `priority` tier;
  `service_tier = "ultrafast"` requests `ultrafast`. Omission is Standard.
  At bind the exact authenticated account and model must advertise the chosen tier;
  no tier is substituted. Either named tier is legal with a non-empty `spawns`
  list: that list controls delegation, not processing tier.
- `protocol` other than `auto` requires the OpenRouter vertical, bare or named.
- `composition = "native-ptc"` selects the vertical's own programmatic tool calling system (spec 02 §6.5); today only Codex Code Mode is enrolled, on Codex `CodeModeOnly` rows and OpenAI API models enrolled as `CodeModeOnly`, and other verticals have none enrolled. It is refused for `openrouter`, `anthropic` and `xai-api`; on `openai` it is valid only for a model the API enrollment table marks `CodeModeOnly` (spec 02 §3.1), checked at load. On a subscription account it is checked at bind.
- `composition = "py-sdk"` in any agent template is a load error: `py-sdk is root-only and has no child result channel`. Select it with `[root] composition = "py-sdk"`, the root settings picker or `--composition py-sdk`. It requires the core single-agent surface and a Direct-capable route; the root opens no topology, and optional tools are refused before inference. `plakous-default` never chooses it.
- Direct API accounts require an enrolled model and an explicit effort on that model's published ladder (`plakd models <account>`); the provider route fixes their wire protocol.
- `max_turns` must be 1 or more.
- `tools` entries are parsed in order: a name outside the closed set, a
  malformed `mcp:` name, a duplicate, or an `mcp:<id>/<tool>` beside the
  `mcp:<id>` that already includes it is refused at its location. Every
  `mcp:<id>` MUST name an `[mcp_servers.<id>]` table in the effective
  config.toml, and an `mcp:<id>/<tool>` MUST name a tool that table's `tools`
  allowlist admits (a table without one admits any name).
- A child's list is never compared with its parent's (chapter 03 §3.1): the
  spawn graph is the capability grant.
- A template named in `[roster] working_set` MUST carry a non-blank
  `description`.

## 5. Named load and save errors

Errors distinguish parse/type problems, unknown or retired names, invalid
semantic choices and scoped-write refusals. The loader identifies the file;
config parse/schema diagnostics give line and column and template diagnostics
identify the template. For retired syntax the diagnostic gives its
replacement or says to delete it; no retired name is accepted as an alias.
Exact diagnostics live in `bin/plakd/src/product_config/load.rs`,
`toml_file.rs`, `templates.rs` and `tool_sections/` in that module.

An untrusted project is a warning and is shown as ignored. A project cannot
clear `root.agent`; it may override it with a valid template, or the operator
may clear it globally. A user write to a project-decided key refuses and
points to project scope.

Config publication has one commit point: the atomic replacement of
`config.toml`. What is published is the file that was already there with only
the keys whose value actually changed rewritten, so an operator's comments, key
order, alignment and blank lines survive a save of one other key, and a key the
file leaves out stays out and keeps its default. A home with no `config.toml` yet is
published with only changed preferences pinned. `plakd config init` and
`config edit` instead create a reference template with every key commented
out and its section headers live, so uncommenting a key pins it in its own
section; omitted keys continue to follow defaults. Every root binding edit copies its current template body into a
fresh unshared name (`default`, `default-2`, and so on), preserving its other
fields and leaving the previous template file untouched. Saves preflight all
existing template bodies and refuse changes to them; edit user or project
files directly, or use the confirmed home `template_put` exception.
`config_patch` never edits a body. Unrelated settings saves do not rewrite templates.

`config_patch`, `template_put` and `profile_put` publish one file per request.
All require a matching content etag and one-use consent; stale
etags return conflict and no write. The shared home publication lock covers
read-current, comparison, complete candidate validation and atomic publication;
CLI home key edits reread under this lock as well. Recheck actual bytes before
publish detects uncooperative editor changes, but the remaining last-instant
editor race is not filesystem CAS. Etag hashes include comments, missing-file
markers and sorted relevant template/profile bytes; revisions are process-
local and generation scoped, not persisted counters. Settings metadata marks
allowlisted fields writable only for an effective config-write principal.

Template changes are closed typed fields, including explicit on_mint/env edits.
Untouched fields/comments survive. New names use exclusive links; an existing
body uses etag-checked rename through a retained, owned no-follow directory
handle. Publication files are 0600. Complete candidate config and previously
valid user-profile references must still validate through the existing parser/
resolver. Names use `[a-z][a-z0-9-]{0,31}` and the existing reserved-name rules;
unrepresentable existing IDs are read-only. No rename/delete or multi-file
transaction is offered. Create template prerequisites, then a profile, then
change root/roster pointers, each with a fresh etag. Invalid candidate/parser
errors return closed field/code diagnostics, never raw user text. A parent
sync failure answers Saved with `published_durability_uncertain:true`, not
a proven no-effect refusal.
Directory creation is synced before publishing a child file. A lost worker
or response deadline after admission answers `operation_outcome_unknown`;
clients reread before another explicitly confirmed edit.

A private atomic-file operation exclusively creates a temporary file, writes
and `fsync`s its contents, publishes it, then syncs its parent directory. Fresh
templates are published with an exclusive hard link so a concurrent file cannot
be overwritten; the config pointer is published by rename. All prerequisite
template files and their directory entries are synced before the pointer write.
A staging failure can leave an unreferenced template, but the active binding
stays unchanged and the result is *before publication*. A failure syncing the
config directory after pointer rename is *published, durability uncertain*;
callers must not roll back as though the old pointer remained active. Invalid
configuration is refused before any publication. Saves never delete templates.

**Scoped writes.** When a trusted project is resolved, every write names its
scope. A **user**-scope save publishes only values and templates the global
home owns: a project-decided key is never absorbed into `config.toml`, and a
project template is never rewritten from a merged in-memory body. A
**project**-scope save requires trust, writes `<project>/.plak/config.toml`
containing only the keys that differ from the global baseline — an equal
value is dropped so the file stays a delta — and stages project templates
under `<project>/.plak/agents/` by the same exclusive-create rule as the
global home. A project file that ends up carrying no overrides is not
written; an existing one is still published through the atomic path.

## 6. Epoch and digest rule

The live `config.toml` is not bind authority for a running tree. At genesis the
resolved config is frozen into an `OrchestrationSnapshot`: the root bind, the
writer mode, the four clamped tree bounds, the epoch rules, the roster (one
`RosterBinding` per closure template: the working set plus every template
reachable from it through `spawns`), and a `templates_digest` over the
canonical rendering of every resolved closure template plus the root
template's body, in name order. A change of file spelling without a change of
resolved tier does not change the digest. The root template has a card only when the closure reaches it.
Each card carries its template's `tools` list. The snapshot also freezes
`tool_sections`: the canonical rendering of every `[tools.<name>]` and
`[mcp_servers.<id>]` table a closure template's list, or the bound root
template's list, reaches — a listed tool with options and no table renders its
defaults, so spelling a default out changes nothing. The same renderings follow
the templates in the `templates_digest` body. The snapshot's own `digest`
covers all of it; an epoch that reaches no table carries no `tool_sections`
field and digests exactly as before the field existed.

Because the digest covers the resolved template **contents**, editing a
template file mid-epoch changes nothing: the running tree keeps binding what
was frozen. The same holds for a referenced tool table: editing an MCP server's
command mid-epoch changes nothing a running tree binds. Editing a table no
frozen list reaches changes no digest at all. The edit takes effect in a new
session at genesis or an explicit profile switch/fork. Existing sessions keep
their frozen epoch; exact reopen does not apply newly edited orchestration,
roster or template settings. Persisted orchestration carry intents are still
settled on open/startup under the existing lease and identity fences. A binding
repair carry remains explicit and submits no prompt automatically.
A profile's
Fork now does not touch the running tree at all: the new session opens a tree
of its own whose genesis freezes the profile's roster (spec 03 §1.2). Two
homes with byte-different but semantically identical templates produce the
same digest, because the digest is taken over the canonical rendering, not the
file bytes.

`plakd config set` on `root.agent`, any `roster.*`, or an epoch-scoped
`orchestration.*` key (all except `turn.auto_continue`) is accepted only with
quiescent persisted trees. Changes apply to new sessions and explicit profile
switches; they do not modify an attached epoch.
`turn.auto_continue` is home-only and Immediate:
it saves without tree quiescence, and the attached interactive host checks
the home file before waking, reading its contents when the file changes.
Every other immediate key saves immediately.

## 7. `plakd config` commands

`config set` defaults to user scope (`global` is a synonym). Project scope
requires a resolved trusted project (§§1, 5). `config trust` fails if no project
is resolved; trust and untrust address the canonical root, never the session
or the `.plak` directory.

`plakd config edit` opens the raw user file without first loading it, so it
remains usable when strict parsing refuses startup. Doctor checks the effective
configuration, including trusted project overlays and all template files; a
refusal points at this editor for the user file or at the named project/template
path, never at `plakd config show`, which requires a valid configuration.

`plakd config show` prints the effective config with its provenance: the
resolved `config_path`, the `project=` line naming the discovered project
home and its trust state, each `warning=`, and an `origin.<key>` /
`origin.template.<name>` line per value saying which file decided it —
`default`, `user`, or `project`.

`config set` accepts only dotted §3 keys and validates a candidate before
publishing (§5). Boolean values are only `true` and `false`. Invalid CLI keys
or values exit 2; invalid configuration files exit 1.
`config edit` selects nonempty `VISUAL`, then `EDITOR`, as a shell command with
the config path passed separately. It uses `vi` only with interactive stdin and
stdout; without a terminal or explicit editor it refuses with exit 2 before
creating the home. Template creation failures propagate instead of launching
an editor on an unavailable file.

Two keys take a value spelling the file grammar cannot:

- `root.agent ""` clears the root pointer. The template file stays: templates
  are file-authored and a save never deletes one.
- `roster.working_set` accepts the file's own array — `'["a", "b"]'` — and a
  shell shorthand splitting on commas or spaces: `a,b`, `a, b`, `a b`. An empty
  value clears the set. The **file** grammar remains the array only; a bare
  `working_set = a, b` in `config.toml` is not a TOML value at all and fails as
  malformed syntax, and `working_set = 3` is the named array error.

`agent.*` is refused (§1). Everything else is `unknown config key`.

## 8. Shipped presets

`bin/plakd/presets/` owns the embedded profiles. Each has a root, worker,
reviewer and researcher; only the root delegates by default. Reviewers
have the file-write ceiling, not a process sandbox. Researcher tools use the
route's enabled retrieval plus `fetch_url` without per-tool overrides;
the card states its scope and the capability line names the tools.
The default roster is one level deep independently of the depth ceiling.

`docs/reference-config/` is the approved Codex preset annotated by the
product renderer; its examples leave tool/server options commented out.
These homes, the built-in profiles and `tests/fixtures/config-scenarios/`
must load offline as ordinary `PLAK_HOME` configurations; the
`product_config_fixtures` integration tests and plakd unit tests check them.
