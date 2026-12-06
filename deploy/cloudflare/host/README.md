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
client's v14 `/wire` socket and relays the owning Tree's view. Runner proof
acquisition and import remain unsupported. The `Line` class is described
below. The
`cloud_admission` table is owned by `plakd-core`; each new instance advances
its generation before answering RPC. Home, Tree and Line admit through their
own stores. An unreadable newer schema returns
`retry_later` without a write.

Configure a browser Access application and a separate Access application for
`/admin/*` with a Service Auth policy allowing only the owner's service token.
Set the two distinct audiences, team issuer, exact HTTPS browser origin and
owner service-token Client ID as described in the Wrangler template. Keep
the service-token Client Secret on the operator side. Mount the external web
build with `run_worker_first = true` so assets never bypass the JWT check.
Set `PLAK_CLOUDFLARE_CONFIG` to the deployment's Wrangler TOML when building,
and check that same file with `python3 deploy/cloudflare/host/check-config.py
<config>` before deploying. The check refuses an assets block without literal
`run_worker_first = true`, including environment overrides. For a deployment
without the web build, remove the entire assets block.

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
tables and the object protocol kernel, then takes its session store over;
the store keeps its own lease admission. Admission fails closed without the
`GATEWAY_KEY` secret. Its runner host instance is `<object key>:<generation>`.
The object is named `line:<line id>`, where the line id is the genesis branch
of the tree's create `operation_id`. It accepts `deliver(stream, batch, ack)`
from its owning tree only: `LineControl` create, interrupt, close and wait
results, and `CommandEffect` starts, each applied once with a stored receipt.
A repeated create must carry the same immutable identity (line, operation,
node identity and binding, home, settings revision, seed, template, runner
and tools), and a command id is remembered for the line's life. Committed feed records go back as
`TreeRequest::Facts` through the outbox, at most 32 records per message with
the projector reads they need; text deltas go to the tree's `projectDeltas`
as latest-wins batches. Model calls use OpenAI Platform Responses or
OpenRouter Chat through gateway v3 custody over the `GATEWAY` binding.

The line builds its agent from Home's settings revision recorded at tree
create (`Home.settingsAt`): the node's template supplies effort, the
settings prompt is compiled into the harness plan, `max_model_rounds`
bounds each turn, and the route supplies the output bound. The tree sends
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
configure refusal refuses the line at once. A
reset after dispatch reopens the session, which reattaches to the gateway
v3 response journal (spec 01 §5.5); without journal evidence the round
settles as an abandoned model request. It is never redispatched.

A seeded create records the tree's `HistorySeed`. The line fetches the
source line's `exportHistory(head)` document and lets the facade install it
only if its seed commitment equals the recorded `history_digest` (spec 03
§14.4). A mismatch or an unexportable head settles the line as
`seed_refused` and reports `TreeRequest::SeedRefused`; a transient export
failure backs off.

The session store is the repository-only `wasm-sql-test` SQL-port fixture.
Replace it with a supported Durable Object backend before any non-preview
hosted session.

The cloudflare gate runs `tests/line-harness.mjs` under workerd with a fake
gateway: it resets the object before and after admission, before the start,
while streaming, and before the line settles a committed terminal, then
checks one dispatch per round and one terminal per admitted turn, the
stored receipt for a duplicate submit, interrupt, close and seeded forks.
The reset controls live only in the harness's `TestLine` subclass;
`check-config.py` refuses a `LINE_TEST_HOOKS` variable.

`tests/e2e.mjs` runs the real Home, Tree and Line with a scripted OpenAI
gateway and a v14 wire client: create, a streamed prompt, a stop mid-turn,
a reconnect, and a root that spawns a child, mails it and waits while the
child submits its result.

## Deploying

`deploy.py` renders the Wrangler config from an owner-private env file
outside the checkout (account, Access audiences, VPC service and secret
file paths), provisions the `GATEWAY_KEY` and `ACCESS_ADMIN_CLIENT_ID`
Worker secrets from files, and deploys the built bundle. Its docstring
lists the keys. Deploys keep the default deferred Durable Object code
updates; the tool has no immediate option.

    python3 deploy/cloudflare/host/deploy.py render  ~/host.env ~/host/wrangler.toml --env preview
    python3 deploy/cloudflare/host/deploy.py secrets ~/host.env ~/host/wrangler.toml --env preview
    python3 deploy/cloudflare/host/deploy.py deploy  ~/host.env ~/host/wrangler.toml --env preview

The `preview` environment may set two test-only knobs that `check-config.py`
refuses elsewhere: `HOME_TEST_HOOKS=enabled` lets the owner stage a runner
pin without pairing proof (`PUT /admin/test/runner-pins/<name>`), for
sessions that never reach a runner; `ACCESS_BROWSER_SERVICE_CLIENT_ID`
lets one Access service token act as the browser principal
`service:<client id>` for a scripted wire client. Both still require the
Access assertion and, for the wire, the Home allowlist.

The relay from `deploy/cloudflare/runner-link` remains a separate Worker
script. When available, configure its class and script in the cross-script
`RUNNER_LINK` binding; W18 connects the runner RPC subchannel through that
binding. The host and relay never share endpoint keys.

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
gate compiles the wasm adapter; `just wasm-worker` runs version discovery and
streamed relay through it with a fake service binding.

### Owner-environment proof (opt-in)

Use a separate, disposable gateway and private VPC binding with only a
synthetic upstream and a separately issued scoped key. Build
`examples/wasm-worker` with `gateway-binding-proof`; its `gateway_version`
export exercises the same Rust adapter. In a private harness (no public
route), install the binding and call that export with the deployment secret.
Verify v3 is selected. For the remaining cases, use the JS adapter directly:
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
