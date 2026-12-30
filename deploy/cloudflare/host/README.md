# Cloudflare hosted entry (preview)

`just steps cloudflare` (or `just cloudflare-host`) builds the Wasm entry and
tests Durable Object admission and Home state against pinned workerd with
local SQLite.
Run `just dev-tools install` first; missing or wrong tool versions fail the
gate. With the pinned tools on PATH, build only the bundle with
`sh deploy/cloudflare/host/build.sh`. The Wrangler template points at
the default bundle under `target/worker` relative to this package. Use default
deferred code updates.

The Cloudflare gate also runs offline ingress tests with Node and pinned
workerd. To run only ingress, use `sh deploy/cloudflare/host/tests/ingress.sh`.

The Worker authenticates all served assets and routes. Home serves the web
client's v14 `/wire` socket and relays the owning Tree's view. The owner
pairs runners with `/admin/runners/<name>/pair` and restores session backups
with `/admin/import`. The `Line` class is described below. The
`cloud_admission` table is owned by `plakd-core`; each new instance advances
its generation before answering RPC. Home, Tree and Line admit through their
own stores. An unreadable newer schema returns
`retry_later` without a write.

Configure a browser Access application and a separate Access application for
`/admin/*` with a Service Auth policy allowing only the owner's service token.
Set the two distinct audiences, team issuer, exact HTTPS browser origin and
owner service-token Client ID as described in the Wrangler template. Keep
the service-token Client Secret on the operator side. Mount the external web
build with `run_worker_first = true` so assets never bypass the JWT check, and
`not_found_handling = "single-page-application"` so a direct visit or reload
of a client route such as `/s/<session>` gets the app's `index.html` from the
assets binding after that check instead of a 404.
Set `PLAK_CLOUDFLARE_CONFIG` to the deployment's Wrangler TOML when building,
and check that same file with `python3 deploy/cloudflare/host/check-config.py
<config>` before deploying. The check refuses an assets block without literal
`run_worker_first = true` or without the single-page-application fallback,
including environment overrides. For a deployment without the web build,
remove the entire assets block.

`GET /api/gateway/status` (browser Access and the Home allowlist) is a
read-only view of the credential gateway. Home sends only `GET /versions`
and v3 admin `status` and `allowance` reads over `GATEWAY` with `GATEWAY_KEY`,
and answers `200` with `gateway: "reachable"`, the latency, the versions and
one row per account the key may relay (`account`, `provider`, `credential`,
`status`, `consent`, `ready`, `email`, `plan`, plus sanitized `allowance`
meters where supported). `email` and `plan` are non-secret presentation text
from the account's gateway identity, or from its allowance view when the
identity omits them, trimmed and bounded to 320 and 64 characters without
control characters, else `null`.
`POST /api/gateway/status` (same-origin `Origin` required) additionally runs a
fenced `POST /v3/refresh` (`mode: "if_due"`) for subscription accounts whose
token is due or whose allowance reports `refresh-required`, then re-reads their
live allowance. Nothing else from the gateway is passed on: no key, identity
digest, wire identity, fingerprint, environment name or repair URL. Without
the binding or the key it sends nothing and answers `503` `unconfigured`. It
also answers `503` with `unreachable`, `refused` (with the gateway's error
code) or `incompatible` when it gets no usable reply. A refused status read
leaves `accounts` null with `accounts_error`.

`GET /api/gateway/accounts` is the same read without the `allowance` reads:
`GET /versions` and one admin `status` call, so it answers without waiting
for any provider. The wire's `session_options` makes the same read, waits
at most two seconds for it, and lists each account's name and readiness by
provider kind, never its email or plan.
`GET /api/gateway/account/<provider>` and
`GET /api/gateway/account/<provider>/<name>` send one admin `status` call
naming only that account and its `allowance` read, and answer
`{account, checked_at}` with the same row projection; `POST` (same-origin
`Origin` required) also runs that one account's fenced refresh when due.
They answer `404` `{error: "unknown_account"}` for an account the gateway
does not know or the key may not relay, and for a path outside the account
grammar a bare `404`.

`POST /api/runners/<name>/dirs` (same-origin `Origin` required, body
`{query?, prefix?}`) asks the paired runner for a bounded listing of the
directories inside its roots and answers `{runner, roots, entries,
truncated}`, where each entry is `{path, name, root, is_git, is_jj}`. Home
opens one relay channel, binds as `home:<uuid>`, sends one read and closes.
A runner that cannot list still answers `200` with empty `roots` and
`entries` and `unsupported: true`, `unavailable: true` or
`refused: "<reason>"`. `GET /api/runners/status` adds each runner's `roots`
from its last listing, `null` until one succeeds.

`GET /api/machines` and `GET /api/machines/<name>` answer what the paired
machines are doing. Home keeps one relay channel open per machine until ten
seconds after the last such request, which also keeps the object awake;
`list_machines` reads the last minute report and opens none.

The private Home RPCs receive `{principal, exp}`, with expiry in Unix seconds.
For a successful `openWire`, Home must issue a short-lived, single-use UUID
ticket as `{kind: "upgrade", ticket}`. The Worker redeems it over the private
Home fetch binding because workerd cannot serialize a WebSocket over RPC.
Home must consume the ticket and recheck admission before opening the
socket; the private request carries no identity header. For settings
`PUT`, ingress requires one strong `If-Match: "<revision>"` tag and passes its
decimal revision as a string to Home. `GET /admin/settings` returns the resolved
document and its ETag (`null` with ETag `"0"` before the first push). A successful
PUT returns the new ETag; a stale one returns `412`. Settings documents cannot
set runner pins.

Home reserves one Tree per creation request ID and waits for its committed
genesis receipt before reporting creation. The workerd test lets the Tree
commit genesis, discards its first reply, then verifies replay after reset.
It also leaves a browser socket open across Home hibernation during a turn
and checks retained attach, gap repair, and draft replay.

## Line object

`Line` admits through one storage admission (app `line`) that covers the line
tables and the object protocol kernel, then takes its session store over.
Its storage is revision 10 (`LINE_STORE_REVISION`), written directly at the
format cut: a line stored at an earlier revision is refused with both
revisions named, answers every delivery fenced and is erased when its
session is deleted, and revision 10 is a rollback barrier for builds that
read only older ones. A tree stored below its format is refused the same
way and erases only itself, on `forget` or, when its session was deleted
before the deploy, in its alarm. It does not read its lines, so their storage
and any runner copies and pins stay, and its delete does not wait for an
active turn. Deploy a format cut only when no Tree or Line storage exists.
Home
storage is revision 7: revision 2 adds `home_session_override`,
`home_usage_event` and `home_blob`; revision 3 adds `home_history_turn`, its
FTS5 index `home_history_fts` and the read-only views `sessions_v`,
`history_turns_v` and `usage_events_v`; revision 4 records when a control
request settled and adds `home_wire_ticket` and `home_wire_upload`;
revision 5 keeps the lines' MCP tool listings; revision 6 moves runner roots,
staged imports and redelivery failure counters into SQLite so no Durable Object
uses KV storage; revision 7 adds `home_project`, whose rows are projects and
the folders that lead to them, and `home_session_folder`, and
a store at revision 6 is migrated in place. The session store is the
facade's epoch-44 row store; open upgrades epoch 43 in place. Epoch 43 is
the last declared format cut: a line
whose session store is from an earlier epoch is refused before admission,
never migrated, and answers every delivery fenced; each activation's open
takes the next writer
generation, which fences the previous one. Admission fails closed without the
`GATEWAY_KEY` secret. Its runner host instance is `<object key>:<generation>`.
The object is named `line:<line id>`, where the line id is the genesis branch
of the tree's create `operation_id`. It accepts `deliver(stream, batch, ack)`
from its owning tree only: `LineControl` create, interrupt, close and wait
results, and `CommandEffect` starts, each applied once with a stored receipt.
A repeated create must carry the same immutable identity (line, operation,
node identity and binding, home, settings revision, seed, template, runner
and tools), and a command id is remembered for the line's life. Committed feed records go back as
`TreeRequest::Facts` through the outbox, at most 32 records per message with
the projector reads they need. Live text goes straight to Home's
`projectDeltas` as latest-wins batches, the first at once and later ones at
most every 100 ms or 2 KiB, with the rest when the turn settles. Home asks
the owning tree's `hasLine` once per line and keeps the answer until the
line or tree closes, so a streaming line does not wake its tree. A root line
also sends the user and assistant prose of each commit to Home's
`indexHistory` (best-effort, like `recordUsage`); Home redacts
credential-shaped text, keeps 16 KiB per entry and the newest 10,000 entries,
and deletes a session's history with the session. Only root lines offer the
read-only `sessions_list`, `sessions_search` (FTS5, falling back to a literal
phrase), `sessions_read` and `sessions_query` tools, which Home answers over
`historyTool` in a transaction it rolls back. Every line offers
`list_machines` over the same call. `sessions_query` admits only one
`SELECT`/`WITH` statement over the three views and `home_history_fts`, checked
token by token with comments removed, and returns at most 200 rows and 64 KiB. Model calls
use OpenAI Platform Responses, Anthropic Messages, xAI Platform Responses or
OpenRouter on the template's wire (Chat, Responses or Messages) through
gateway v3 custody over the `GATEWAY` binding. The
Anthropic and xAI routes take a reviewed model and require a template effort
that model publishes; they bound input at the model's working window (below
its long-context price threshold) and output at its own limit.

Claude, Codex and SuperGrok subscription lines use the login the gateway
holds for the account: the gateway keeps the tokens, the refresh and the
compatibility consent, and the line refuses an account whose gateway facts
do not show current consent to the pinned notice. Claude takes an enrolled
model; Codex and SuperGrok read their catalogs through the gateway. A Codex
or SuperGrok line first asks Home's `codexCatalog` or `grokCatalog` for the
document another line of the same Ready login read, and adopts it within
its catalog window without a catalog request; a live read goes back through
`shareCodexCatalog` or `shareGrokCatalog` (best-effort). Home keeps at most
32 such documents of both kinds in memory and none in storage, so an
evicted Home only means a live read. Every
subscription catalog read, refresh and inference dispatch takes a permit
from the request gate of the line's session construction, and each root
turn and compaction claims its own inference allowance from it.

The line builds its agent from Home's settings revision recorded at tree
create (`Home.settingsAt`): the node's template supplies effort, the
settings prompt and the working agreements its tools earn are compiled
into the harness plan, `max_model_rounds` bounds each turn,
`compaction_enabled` and the template's or home's `trigger_percent` drive
automatic compaction, and the route supplies the output bound. The tree sends
the node's granted topology tools (spawn, mail, list, wait, interrupt,
close and, for children, submit) with the create. The line presents them
directly; each call is keyed by its turn and provider call id, sent to the
tree as `TreeRequest::Topology` through the outbox, and answered from the
tree's receipt or, for a parked wait, its later wait result.

A turn settles only on a published feed fact naming its command: its
`CommandRejected` or its single `TurnTerminal`. A start the runtime refused
without recording it is retried with exponential backoff, or after the
session is released and reopened when the driver shut down; it is re-issued
under the same command id. After eight consecutive refused starts or
reopens without a retry hint the line settles `refused` and reports
`TreeRequest::LineRefused`, and the tree holds the node for recovery. A
transient configure failure (settings read, gateway custody, discovery)
backs off up to five minutes without counting toward that bound, and a
wake before its retry time does not configure again; a deterministic
configure refusal refuses the line at once. Outbox redelivery between
objects (Line to Tree, Tree to Line, Home to Tree) retries first after 1 to
2 s as before, then doubles per consecutive failure up to five minutes, and
a settled delivery resets it. The count is kept in the sender's storage, so
an object released or evicted while it waits keeps backing off. A
reset after dispatch reopens the session, which reattaches to the gateway
v3 response journal (spec 01 §5.5); without journal evidence the round
settles as an abandoned model request. It is never redispatched.

A seeded create records the tree's `HistorySeed`. The line fetches the
source line's `exportHistory(head)` document and lets the facade install it
only if its seed commitment equals the recorded `history_digest` (spec 03
§14.4). A mismatch or an unexportable head settles the line as
`seed_refused` and reports `TreeRequest::SeedRefused`; a transient export
failure backs off.

A bound runner owner keeps its channel, which keeps the object in memory
and billed. So once no call, background task or runner owner holds its
actor, the object releases that activation: the session and its buffers
are dropped without a graceful release, and the next activation reopens
under a newer writer generation. A settled line then has no
alarm and can hibernate. A line parked on a backoff or retry waits on its
durable alarm. The next call or alarm admits a new activation, as after an
eviction. A turn waiting on a tool call, such as a child `wait`, stays in
memory until the call is answered.

A settled root line that holds its open session is kept for a warm window
first, `LINE_WARM_MS` (600000 ms when unset, at most 840000, `0` releases at
once), on one timer that each call or alarm restarts, so a follow-up turn
finds its session open and reports `configured warm`. Its runner channel
still goes back 2 s after the turn; its next turn starts at once and binds
again beside its first model call as the same host instance, which the
runner lets re-adopt its owner. A runner call of the turn waits for that
bind rather than opening another channel, and a turn that calls no tool
still gives the channel back 2 s after it ends. While the runner has no free
channel the turn still starts, and its runner calls wait for one on the 1 s
pace a reopen waits on. A spawned
child, a parked line and a closed line are released at once. The window
costs duration while it lasts, about 77 GB-s per idle root line at the
default, and nothing once it ends.

Each line object keeps its sessions in the facade's `sessions-wasm-sql`
store over its own SQLite storage (spec 01 §5.2): one session and branch,
fenced by a durable generation on every open, with object bytes chunked
below the platform's row limit.

The cloudflare gate runs `tests/line-harness.mjs` under workerd with a fake
gateway: it resets the object before and after admission, before the start,
while streaming, and before the line settles a committed terminal, then
checks one dispatch per round and one terminal per admitted turn, the
stored receipt for a duplicate submit, interrupt, close and seeded forks.
Its `hibernation` stage checks that a settled line, and one parked on a
settings outage, release their activation and arm no keepalive, then evicts
each and checks that its durable state and the alarm resume it with one
dispatch per turn. Its `failed_admission` stage fails a line's startup after
the generation advance, once from its constructor and once from a call after
a release, and checks that the object is reset and the next call admits
again from committed state and serves its turn. Its `delivery_backoff` stage
has the tree refuse a line's facts from a turn's start until 250 ms after it
refused the turn's terminal, for a text turn and a turn with a tool call, and
checks that the terminal arrives within the first redelivery's few seconds:
only failed scheduled redeliveries back the line off, not the turn's own
commits. The
harnesses set `LINE_WARM_MS` to `0`; the runner harness's `warm` stage
gives one root and one child line a window and checks that the root's
follow-up turns reuse its session after its channel went back, that it
releases with no timer or alarm once the window ends, and that the child
releases at once.
The reset controls live only in the harness's `TestLine` subclass;
`check-config.py` refuses a `LINE_TEST_HOOKS` variable.

`tests/e2e.mjs` runs the real Home, Tree and Line with a scripted OpenAI
gateway and a v14 wire client: create, a streamed prompt, a stop mid-turn,
a reconnect, and a root that spawns a child, mails it and waits while the
child submits its result, then forks an idle session and checks that the
fork reads its source's turns and that the two then diverge. It also reads
Home's gateway status and checks the readiness projection, that no gateway
field outside it leaks, and the degraded answers.

## Deploying

`deploy.py` renders the Wrangler config from an owner-private env file
outside the checkout (account, Access audiences, VPC service and secret
file paths). Its docstring lists the keys. `deploy.py deploy` uploads no
Worker secrets, so run `deploy.py secrets` after creating or rotating
`GATEWAY_KEY`, `ACCESS_ADMIN_CLIENT_ID` or `RUNNER_EDGE_KEY`.
Deploys keep the default deferred Durable Object code
updates; the tool has no immediate option.

    python3 deploy/cloudflare/host/deploy.py render  ~/host.env ~/host/wrangler.toml --env preview
    python3 deploy/cloudflare/host/deploy.py secrets ~/host.env ~/host/wrangler.toml --env preview
    python3 deploy/cloudflare/host/deploy.py deploy  ~/host.env ~/host/wrangler.toml --env preview

The `preview` environment may set one test-only knob that `check-config.py`
refuses elsewhere: `HOME_TEST_HOOKS=enabled` lets the owner stage a runner
pin without pairing proof (`PUT /admin/test/runner-pins/<name>`), for
sessions that never reach a runner. Any environment may set
`ACCESS_BROWSER_SERVICE_CLIENT_ID`, which lets one Access service token act
as the browser principal `service:<client id>` for the `plak` CLI or another
scripted wire client. It still requires the Access assertion and, for the
wire, the Home allowlist.

## Self-hosted local mode

`local/run.sh` serves the same Worker bundle and the same SQLite Durable
Objects (`Home`, `Tree`, `Line` and the `RunnerLink` relay) on this machine
under the pinned workerd, with no Cloudflare account and no Access setup.
workerd runs on macOS and glibc Linux:

    just dev-tools install
    sh deploy/cloudflare/host/local/run.sh            # http://127.0.0.1:8788

It builds the bundle into the state directory on first start (`--rebuild`
rebuilds it, `--bundle DIR` uses one built by `build.sh`). The state directory
(`--state`, default `$XDG_STATE_HOME/plak-local`) keeps each object's SQLite
storage under `durable/`, so sessions, settings and history survive restarts
and rebuilds; back up that directory with workerd stopped. One host serves a
state directory at a time: a second `run.sh` on the same directory is refused
while the first runs.

The local host has its own entry module, `local/worker-local.mjs`, which
exports the Worker's objects unchanged and passes `local/local-auth.mjs` to
ingress in place of Cloudflare Access. The Cloudflare bundle's `worker.mjs`
never imports either, so a deployment has no local authentication path, and
`check-config.py` refuses the local bindings in every environment.

Ingress admits plain HTTP from exactly `http://127.0.0.1:<port>`. A browser
request acts as one local principal (`--principal`, default `local@localhost`)
when it presents the random `browser-token` from the state directory, as the
`plak_local` cookie or as `Authorization: Bearer <token>`. `run.sh` prints the
token file path. Open `http://127.0.0.1:<port>/?token=<browser-token>` with its contents: it
sets the token as an `HttpOnly`, `SameSite=Strict` cookie and redirects to
`/`, so the token leaves the address bar and history. `/admin/*` acts as the
Home owner only with `Authorization: Bearer <owner-token>`, the other random
file in the state directory. Both files are `0600`. Host, origin, socket and
write-origin checks are unchanged. The local authenticator is fail-closed:
ingress refuses every request (`503`) unless `PLAK_LOCAL_MODE` is
`loopback`, no Access binding (`ACCESS_ISSUER`, either audience or
`ACCESS_BROWSER_SERVICE_CLIENT_ID`) is set, the origin is a loopback HTTP
origin with a port, and the principal and two distinct tokens (32 or more
URL-safe characters each) are present.

A first start has no settings. Push a settings document whose `principals`
name the local principal, as the owner. `curl -K -` reads the header from
standard input, so the token stays out of the process list:

    state=~/.local/state/plak-local
    printf 'header = "Authorization: Bearer %s"\n' "$(cat "$state/owner-token")" |
        curl -K - -X PUT -H 'If-Match: "0"' --data @settings.json http://127.0.0.1:8788/admin/settings

Model calls go through a local `plak-gateway` over loopback HTTP. Initialize
it with a TCP listener, issue this host a caller key, and pass both:

    plak-gateway init --tcp 127.0.0.1:7878
    plak-gateway caller add local-host --source 127.0.0.1/32 --relay anthropic --key-out ~/host-key
    sh deploy/cloudflare/host/local/run.sh --gateway 7878 --gateway-key-file ~/host-key

Without `--gateway`, `/api/gateway/status` answers `unconfigured` and lines
refuse admission. `--web DIR` serves a web client build behind the same
ingress checks: a path with a file extension is an asset file, and any other
path gets `index.html` for client routes. The relay object runs locally, but
its runner edge admits runners only through Access, so local runner pairing
is not offered: the host binds no `HOME_ID` or `RUNNER_EDGE_KEY`, runner
presence reads unknown, and pairing answers `501`.

`sh deploy/cloudflare/host/local/test.sh [BUNDLE]` is the offline proof. It
starts a real loopback `plak-gateway` (`PLAK_TEST_BINARY`, when set, instead
of a fresh build) and the local host on a temporary state directory, checks
HTTP and v14 wire readiness, the browser sign-in and the refusal of requests
without a token, pushes and reads Home settings (including a stale
`If-Match` refusal and the owner-token refusals), checks that a second host
on the same state is refused, restarts workerd, and verifies that the
settings, their revision and the Home identity persisted with a newer object
generation. `smoke.sh` runs it on its bundle.

## Runners

A line placed on a runner registers the coding tools: `read`, `edit`, `write`,
`bash` and the process tools. Each call runs as a keyed runner effect, journaled in
the line's SQL before it is sent and answered from the journal afterwards;
a retried or reset call replays its key and gets the runner's retained
outcome, never a second run. A reset during a call settles it as an unknown
outcome; the line still records and acknowledges the runner's retained
answer, but the model does not see it. A call is reported as having had no effect
only if its channel, bind or owner transfer failed before it was claimed,
or a replay is answered `NotSeen`; any other failure after the claim is an
unknown outcome. A call the line can no longer learn (another runner
instance, beyond the runner's retention, or a newer owner) is recorded as
unknown and stops being runner work. The line binds as host `HOME_ID`, instance
`<object key>:<generation>`, only when it has runner work. After a reset
it reopens its session first, transfers from the runner's accepted owner
to the reopened session's newer owner, then replays the recorded keys;
it renews the lease from a generation-scoped timer at a third of the
lease while a turn or call is unsettled; when idle it closes its channel and
the lease lapses, so the runner orphans the line and keeps promoted jobs.

The relay from `deploy/cloudflare/runner-link` stays a separate Worker.
Bind its `RunnerLink` class in the cross-script `RUNNER_LINK` binding and
set `"hosted": true` on the relay route in its `LINK_POLICY`. Each object
opens its own channel leg through that binding; the relay asks the runner's
uplink to dial a matching leg. The pinned TLS 1.3 raw-key carrier runs in
the object, so the relay sees only ciphertext and holds no endpoint key.
Configure:

- `HOME_ID`: the home ID runners consent to with `plak-runner allow <home-id>
  --edge-key <host public key>`.
- `RUNNER_EDGE_KEY` (Worker secret): the hosted endpoint's private key, the
  base64url (no padding) encoding of the file `plak-runner edge-key
  generate` writes. `plak-runner edge-key public` prints its public key.
- `RUNNERS`: a JSON object of proven pairings by runner name, each
  `{"relay": <the runner's exact relay URL>, "runner_key", "runner_id",
  "machine_id"}`.

Runners bind on the protocol version; the source revision and flavor in
the Bind are evidence only. `PLAK_SOURCE_REVISION` and `PLAK_HOSTED_FLAVOR`
stamp that evidence, and a runner built before protocol binding still
compares the exact triple: until every paired runner is upgraded, build the
host with both set to those runners' values. Home proves each pairing over a
fresh channel with a candidate key and saves the pin only if the runner's key, machine, protocol and
bind admission all check out. Building the module needs a Clang with the wasm32
target for ring.

The cloudflare gate runs `tests/runner-harness.mjs` against the real relay
object and a fake runner (built with `runner-fixture`) with per-run keys:
cuts before and after the runner accepts a call and after its answer, a
reset mid-call, re-adoption only with runner work, an idle lapse that
keeps a promoted job, a tampered runner record and a runner that overruns
the relay window. Its `durable_send` stage resets the line when the runner
receives its call and checks that the successor already holds the call's
record and never runs it again: the record is committed before the request
leaves, against an in-process reset, not a crash or power loss.

## MCP servers and Code Mode

`LINE_TOOLS` (a JSON variable) gives settings templates Streamable HTTP MCP
servers; a template it does not name gets none:

```json
{ "templates": { "root": { "mcp": ["lebop"] } },
  "mcp": { "lebop": { "url": "https://lebop.example/mcp", "binding": "LEBOP",
    "bearer_secret": "LEBOP_TOKEN", "headers": { "X-Lebop-Workspace": "ws-1" },
    "tools": ["search"] } } }
```

A server is reached over the service binding `binding` names, else over
Fetch to its `https://` URL; `bearer_secret` names the Worker secret sent as
`Authorization: Bearer`, and `tools` is an optional allowlist. Each
configure lists the server and registers its tools as
`mcp__<server>__<tool>`, deferred behind `tool_search` and `tool_call` (or
`tools.search` and `tools.call` in a cell) unless its `exposure` is `eager`.
Home keeps each server's listing (`mcpListing`, `recordMcpListing`, schema
revision 5) for an hour, so a line builds its tools from it at once and
refreshes a stale one in the background; a server without one is listed
live, all such servers at once. A server that cannot be listed is reported
degraded and left out of that line. With `"gateway": true` the bearer stays
in the credential gateway's `mcp-<server>` account, pinned to the URL. A
missing server or secret refuses the activation.

The retired `code_mode` key is refused, in `LINE_TOOLS` as in a settings
document's `line_tools`: Code Mode comes from a template's `composition`. A
line whose session froze the old `code_js` and `code_py` no longer reopens;
its work continues on a new line.

A settings template whose `composition` is `code-mode-js` or `code-mode-py`
presents the model only `exec` and `wait` over one cell session; the line's
other tools, its MCP servers and the runner's coding tools, are what a cell
calls. Such a cell
outlives the call that started it: `exec` runs it for a yield window and
`wait` observes it again, in the same turn or a later one, also after the
line was evicted. `CODE_MODE_HEAP_MIB` (a JSON variable such as
`{"javascript": 16, "python": 32}`) sets these cells' heap bounds in MiB,
1 to 4096; a bound omitted or `null` keeps its default, and any other value
refuses every line. The defaults fit a Cloudflare isolate, and a
self-hosted workerd may raise them: `local/run.sh` passes
`PLAK_LOCAL_CODE_MODE_HEAP_MIB` through as the variable.

Cells run inside the object's Wasm under heap, fuel, output and running-time
bounds; between fuel slices a cell yields to the object's event loop and
checks for a stop. While a cell waits on its nested calls it exists only as
suspended bytes in the object's `line_code_cells` table. Nested calls run
under call ids derived from the cell, under the line's tool policy, and a
nested runner call is keyed in the runner journal by its derived id, so a
nested command never runs twice. Each nested call shows in the transcript
as its own tool row, with `cell_id` and the starting call as
`parent_call_id`, while the cell runs and on any later attach.

With `external_agents`, a root line (never a spawned child) also registers
`external_agent_spawn`, `external_agent_list`, `external_agent_status`,
`external_agent_read`, `external_agent_send` and `external_agent_wait`.
They run Amp threads with the credential gateway's `amp` token. The Worker holds no
Amp token: each call relays through `GATEWAY`, which adds the token only on
the pinned `https://ampcode.com/api/v2` Threads calls. Line start never asks
the gateway about `amp`; while it holds no ready token, each call answers
with the remedy `plak-gateway key set amp`. Spawn and send spend the Amp
account's credits, so a template opts in explicitly.

A server's `binding` and `bearer_secret` may not name the Worker's own
bindings, secrets or variables (`GATEWAY`, `GATEWAY_KEY`, `HOME`, `TREE`,
`LINE`, `RUNNER_LINK`, `RUNNER_EDGE_KEY`, `HOME_ID`, `RUNNERS`, `ASSETS`,
the Access settings, `LINE_TOOLS`, the local-mode tokens and the test
hooks). A settings document's `line_tools` is refused when it does: when a
server URL is not `https://`, carries credentials or is malformed, or when a
header is a credential or a transport header such as `Host`. Only the
owner's `PUT /admin/settings` may change `line_tools`; a browser settings
push must carry the stored table unchanged. Each MCP request after `initialize` is
bounded to 30 s, and an event-stream reply is read only until its response
arrives.

The `host:codemode_mcp` workerd stage proves both against an in-workerd
server that keeps lebop's `POST /mcp` contract, inspecting each cell's
stored snapshot while its MCP call is held.

## Private gateway binding

This adapter requires v3 for custody. It does not enable production hosted-line
custody. See the [gateway guide](../../../docs/user-guide/gateway.md#private-workers-vpc-binding)
for provisioning and the effect on remote native TCP callers.

- In the Worker entry module, install the deployment's private VPC service
  binding with `installGatewayBinding(binding)` from `gateway.mjs`. Initialize
  it once, before constructing custody; do not expose an installation API to
  request handlers. Only the installed binding's Fetch method is used.
  Installation refuses runtimes that do not support `RequestInit.cache:
  "no-store"`; the local proof uses compatibility date `2026-11-29`.
- Include `gateway.rs` in the wasm embedder. Include `gateway.mjs` next to the
  generated wasm-bindgen JavaScript. Construct `GatewayCustody` with
  `GatewayBindingTransport` and the distinct caller key from deployment
  secrets. Use the same runtime scope as other facade HTTP ports. Offline
  OpenAI Platform embedders use the custody's key source and pass its route
  transport to `OpenAiPlatformModel::with_http_gateway`. A reopened SQL-port
  line then uses that same binding for response-only recovery.
- Provision the service origin with `connectorOrigin(port)` from
  `connector-origin.mjs`. It accepts only a numeric TCP port and emits only an
  IPv4 loopback HTTP origin. Configure the private service with that origin and
  use the same port in the gateway configuration. The gateway cannot verify
  an independently edited tunnel configuration or identify a connector from
  its loopback source.

No account, binding ID, key, service address, or routing table belongs in the
Worker source. The logical URL `http://gateway.invalid` is not a DNS
destination.

### Offline proof

`just gateway-vpc-offline` runs the production JavaScript adapter with a fake
binding over real loopback TCP to an offline test-support build of the
gateway. It uses synthetic provider traffic and verifies the key and source
scopes, fixed destination, redirect policy, and streaming through drain. The
tooling gate runs it when Node supports lossless JSON integers. The standalone
gate compiles the wasm adapter, and the host smoke streams Line turns through
it against a fake gateway.

### Owner-environment proof (opt-in)

Use a separate, disposable gateway and private VPC binding with only a
synthetic upstream and a separately issued scoped key. In a private harness
(no public route), install the binding and use the JS adapter directly:
submit a v3 facts call with `prepareGateway` and inspect the status and body
with `gatewayHead` and `gatewayChunk`. Use the returned fence to build an
ordinary v3 relay without a reservation; verify its frames through End.
Repeat facts with the wrong key and with a key scoped to another source;
neither may succeed.
While a relay is open, request drain through the local operator socket;
verify an attached, active stream can finish within the drain deadline and
new work is refused. Drain does not wait for retained output to be replayed.
Do not enable hosted-line custody or use real provider credentials in this
trial. The offline proof does not qualify any VPC deployment.

## Schema migrations

`Home` revision `6` and `Tree` revision `3` are a **declared format cut** that
eliminates all Durable Object KV storage in favor of SQLite tables:

1. While the old Home still admits you, stop new work and use the old
   owner credentials to save the body of `GET /admin/settings` outside the
   state directory (`0600`). Verify the JSON. `null` means no settings yet.
2. Retire the old sessions, including archived ones. **Reset loses session
   state.** Deploy a fresh Home with fresh object namespaces on Cloudflare;
   do not point it at old Trees. For local `workerd`, stop `local/run.sh`,
   move the entire `--state` directory aside and restart with an empty one.
   Use the newly generated local tokens.
3. Check `GET /admin/settings` on the new Home for ETag `"0"`. As owner,
   `PUT /admin/settings` with `If-Match: "0"` and the saved non-null JSON
   body. Expect `204`; on `412` read again rather than overwriting changes.
   Verify settings and re-pair any runners. Settings do not restore pins.

- `Home` storage is written at revision `7`, `Tree` storage at revision `4`,
  and `Line` storage at revision `10`. A `Home` at revision `6` and a `Tree` at
  revision `3` are migrated in place; any other object stored at an earlier
  revision is refused without migration. Before this build, deploy the one that
  reads `Tree` revision `4` and still writes `3`: only that one can be rolled
  back to.
- Each bump is **forward-only**: once an object activates on a newer Worker, an
  older Worker that reads only an earlier revision refuses to open its storage
  until rolled forward again. Keep a settings export before deploying a schema
  bump.
