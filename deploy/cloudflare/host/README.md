# Private gateway binding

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

## Offline proof

`just gateway-vpc-offline` runs the production JavaScript adapter with a fake
binding over real loopback TCP to an offline test-support build of the
gateway. It uses synthetic provider traffic and verifies the key and source
scopes, fixed destination, redirect policy, and streaming through drain. The
tooling gate runs it when Node supports lossless JSON integers. The standalone
gate compiles the wasm adapter; `just wasm-worker` runs version discovery and
streamed relay through it with a fake service binding.

## Owner-environment proof (opt-in)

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
