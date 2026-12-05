# Native runner link

This Worker exposes a WSS rendezvous; a hibernating Durable Object forwards
opaque byte chunks. It does not terminate the runner carrier, authorize
runner operations, store jobs, or remember raw stream data. One host leg
and one runner leg may be live for a machine. Losing either leg resets both.

Copy this directory outside the repository and set the account,
hostname and routes there. Protect the hostname with a Cloudflare Access
**Service Auth** policy using distinct service tokens for the two roles.
Do not use a bypass policy. Configure `ACCESS_ISSUER` as the exact team
origin, and `LINK_POLICY` as a JSON object keyed by the exact rendezvous path:

```json
{
  "/v1/<deployment>/<machine-fingerprint>/<host-id>": {
    "audience": "<Access application audience>",
    "host": "<signed Access common_name for the host service token>",
    "runner": "<signed Access common_name for the runner service token>",
    "generation": 1
  }
}
```

Service-token secrets and endpoint private keys go only in the endpoint
files, never in Worker configuration. The Worker requires a signed Access
assertion for the exact application and checks the authenticated actor
against the requested role and path. The DO uses the assertion's expiry
to close both legs and require fresh credentials. To revoke ingress
before expiry, revoke the token in Access, raise the route's generation
in deployment configuration and send an authenticated POST to the route
with `Plak-Runner-Reset: 1` and `Plak-Runner-Role` for an allowed role.
Old-generation admissions are refused. Endpoint consent and key revocation
are independent of relay admission.

Run `just runner-link` with Node.js 22+ and workerd 2026-11-29 (or set
`PLAK_WASM_NODE` and `PLAK_WASM_WORKERD`). The same check runs in the tooling
gate and reports a SKIP if the pinned tools are not installed.
