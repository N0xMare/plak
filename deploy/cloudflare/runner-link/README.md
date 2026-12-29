# Native runner link

This Worker exposes a WSS rendezvous; a hibernating Durable Object forwards
opaque byte chunks. It does not terminate the runner carrier, authorize
runner operations, store jobs, or remember raw stream data. Each machine has
one primary runner leg and at most one primary host leg. Hosted objects use
separate channel pairs over the same rendezvous. On the primary pair, host
pairing, inspection and qualification send `Plak-Runner-No-Replace: 1` and
receive HTTP 409 when the host leg is occupied. Owner binds and reconnects
can replace the primary pair.

Copy this directory and its sibling dependency `../host/src/access.mjs`
outside the repository, preserving their relative paths. Set the account,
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

A hosted host reaches the object only through a cross-script Durable
Object binding in its own Worker; set `"hosted": true` on the route to admit
it. Bind the namespace to no other script: any script with the binding is
relay ingress for hosted channels. Each hosted object gets its own channel:
the relay sends `edge-open-v2:<channel>` on the runner's primary leg, and
the uplink dials a runner leg with `Plak-Runner-Channel: <channel>` that is
paired with exactly that hosted leg. The relay admits at most 128 hosted
legs per machine; a positive integer `MAX_CHANNELS` var sets that cap,
values above 256 are clamped to 256, and any other value keeps 128. Each
runner uplink serves at most 128 channels at once; `PLAK_RUNNER_EDGE_CHANNELS`
sets 1 to 128, and any other value, including one above 128, keeps 128. The
primary leg declares that number in a `plak-runner-channels` header (1 to
256); a primary leg without it counts as 32, the cap of uplinks before the
header. A machine admits the lower of the two caps. A hosted leg past it is
refused at once with `429` and a JSON body `{used, cap}`, and the hosted
object retries shortly instead of waiting for a dial that would not come.
`/hosted-status` reports `{online, channels, cap, load, checked_at}`, where
`cap` is `null` while the runner is offline. The relay answers a runner's
primary leg upgrade with a `plak-runner-load` header; only then does the
uplink send `edge-load-v1:{jobs, load1, mem_used, mem_total}` on it, once a
minute, because an older relay closes a leg on text it does not know. `load`
is the last such report with its `sampled_at`, or `null`; a malformed one
closes the leg. The header's value is `2`, which asks a newer uplink for its
machine's `readings` too, at most 4096 bytes in all; the relay passes them on
unchecked. Each report wakes the object, which a probe does not.
Channel pairs have the same chunk and credit bounds as the primary pair and
fail alone, as does an expired leg; a new generation or reset closes every
leg. Hosted legs live at most 15 minutes (`HOSTED_TTL_MS` may shorten it),
after which the object binds anew. The uplink serves each channel with its
own carrier and daemon connection; losing the primary leg ends the uplink's
channels too, and objects reconnect through the restarted uplink.

An older uplink treats a channel request as an unexpected relay message and
drops its primary leg (it then reconnects and drops it again on the next
request); older relays refuse the channel header. Set `"hosted": true` on a
route only after every uplink that dials it runs a build with channel
support.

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

The optional workerd check uses the host's pin in `tools/gate/dev-tools.pins`.
Run `just runner-link` with Node.js 22+ and that workerd version on PATH
(or set `PLAK_WASM_NODE` and `PLAK_WASM_WORKERD`). The tooling gate reports
the check as skipped if the tools are not installed.
