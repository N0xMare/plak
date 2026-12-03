# Protocol 14 client contract

Protocol 14 retains the shapes described in the
[protocol 13 predecessor reference](../13/README.md) except for
the version and two required unsigned counters on `attachment_status`.
`plakd wire schema` publishes the served schema; the [normalized schema pin
fixture](../../../bin/plakd/tests/fixtures/protocol-14-wire-schema.json)
and the [client](../../../crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-client.jsonl)
and [host](../../../crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-host.jsonl)
examples are checked offline. The build-independent
SHA-256 pin is
`aac3305a1854ec580a4435ccef73da40216b8bf6be7acca3a70b7f53d0dd11f6`.

The host requires a protocol 14 Hello. A protocol 13 Hello receives only
`version_mismatch` naming host version 14; clients that support both
versions reconnect using the matching build.

A host can emit the existing `host_lifecycle` advisory with
`phase: "stopping"` and `reason: "cross_key_upgrade"` for an
operator-marked upgrade stop. It is neither a final delivery verdict
nor proof that a successor will be available.

- `states_replaced`: queued states superseded by a newer state of their kind.
- `events_dropped`: numbered events other than text deltas refused or
  evicted for room.

These counters plus `deltas_evicted` and `patches_skipped` equal the number
of missing event numbers across the first `seq_gaps` discontinuities on
this attachment. The counters lag buffered output until the writer commits
it. A loss with no later committed event is not yet a gap, even if the
producer queue is empty. `baselines_sent` counts complete logical pages;
`bytes_queued` and `queue_len` are instantaneous producer gauges.

All baseline parts, including queued repair baseline parts, stay outside
the event sequence. This keeps the same multipart assembly rules and avoids
introducing a second sequenced frame type. The client should neither advance
nor reset the event sequence on a repair baseline. A fresh attachment
resets it; retained catch-up patches are still numbered from one.
