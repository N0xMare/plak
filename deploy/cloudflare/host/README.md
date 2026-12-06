# Cloudflare hosted entry (preview)

`just steps cloudflare` (or `just cloudflare-host`) builds the Wasm entry and
tests Durable Object admission against pinned workerd with local SQLite.
Run `just dev-tools install` first; missing or wrong tool versions fail the
gate. With the pinned tools on PATH, build only the bundle with
`sh deploy/cloudflare/host/build.sh`. The Wrangler template points at
the default bundle under `target/worker` relative to this package. Use default
deferred code updates.

This entry does not serve assets, expose routes or run sessions yet. W12–W16
will connect line, tree, home, wire and authenticated ingress to these bindings.
The `cloud_admission` table is owned by `plakd-core`; each new instance advances its
generation before answering RPC. This build writes and reads revision 1, whose
catalog holds only that table; an object is created only when it has no other
tables. A newer unreadable revision returns `retry_later` without a write.
A later build that adds revision 2 reads it before any build writes it.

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
  secrets. Use the same runtime scope as other facade HTTP ports.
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
