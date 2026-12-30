# Protocol 14 client contract

`plak-wire-schema` (`cargo run -p plakd-wire-types --features schema --bin plak-wire-schema`)
prints the served schema; the [schema
fixture](../../../crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-wire-schema.json)
and the [client](../../../crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-client.jsonl)
and [host](../../../crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-host.jsonl)
examples are checked offline. The build-independent
SHA-256 pin is
`50197af46ef0570ec64c6dd805d6662b07eb724ed33df5c9abc51c84dbaec725`.

The host requires a protocol 14 Hello. A protocol 13 Hello receives only
`version_mismatch` naming host version 14; clients that support both
versions reconnect using the matching build.

A host can emit the existing `host_lifecycle` advisory with
`phase: "stopping"` and `reason: "cross_key_upgrade"` for an
operator-marked upgrade stop. It is neither a final delivery verdict
nor proof that a successor will be available.

`attachment_status` carries two required unsigned counters:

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

## Frames and fields

- `op: older_history`, `answer: history_started`, `frame: history_page` and
  `refusal: cursor_expired`: prepend completed cursor pages; on expiry, attach
  for a fresh baseline.
- `op: read_transcript_row` and `answer: transcript_row`: fetch bounded body
  slices by row and UTF-8 byte offset.
- `op: attachment_status`, `answer: attachment_status_requested` and
  `frame: attachment_status`: consume the counters; only an addressed
  status frame includes `request_id`.
- `frame: blob_refused`: discard that staged blob and don't use its ID in
  an intent.
- `projects` in `hello.caps`: a host that serves projects answers it in
  `welcome.caps`, and that socket's directory rows then carry `project`, the
  id and name of the session's project. Without it no row does.
- `op: new_project_session`: create a session from a stored project on one
  machine. It needs no capability and is answered as `new_session` is. Send
  it only to a host that answers `projects`.
- Directory row `preview`, `cost_root`, `cost_tree` and `superseded_by`:
  display the available facts and use the successor ID instead of treating a
  predecessor as the current session.
- `observation: root_account` (state, root attachments): the root's account, a
  move under way and the usage limit it is under. The limit stays while a turn
  the host started runs, but the root then refuses a wait and a move as busy.
  The host sends it only to a client whose `hello.caps` names `root_account`;
  its own `welcome.caps` names it when it serves this and the three requests
  below.
- `op: continue_at_reset` and `op: cancel_continue`: schedule or withdraw one
  resubmission of the failed turn `root_account.limit.turn_id`. Offer it only
  with a `resets_at`; `continue_at` shows that it is scheduled.
- `op: move_root_account`: move the root from the account the user saw, `from`,
  to another of its kind, `to`. With `turn_id`, the `limit.turn_id` the user
  saw, the host resubmits that turn there once; without it, it resubmits
  nothing. It refuses the request when either is out of date. `moving_to` shows
  an accepted move until the root runs on the new account.
- `refusal: account_choice_refused`: why one of those three changed nothing.
- Directory row `attention` `usage_limit.continue_at`: the session waits for
  this time and needs nothing from the user. The host sends it only to a client
  whose `hello.caps` names `root_account`, and drops it when the wait ends.
- Directory row `account`: the account the session's root runs on. The host
  sends it only to a client whose `hello.caps` names `root_account`. A row
  without it belongs to a session that has not changed since the host learned
  to tell it: treat its account as unknown.
- Profile role `template`: use the exact name; `label` remains display text.
  Template body `resolved_tools`: render the tool names and their origins
  without treating the declared `tools` list as the runtime menu.
- `hello.caps` and `welcome.caps`: optional functions by name. A client
  names those it decodes, and the host answers with the ones it serves too.
  Each side ignores a name it doesn't know, and an older host answers an
  empty list. With `agent_updates` the host sends `agent_transcript_stream`
  and `agent_activity` on this connection; without it, it sends neither.
- `agent_results` in `hello.caps`: in `topology_navigator_snapshot`, each node
  whose current attempt sealed work has `result`, which says what became of it:
  `waiting`, `applied`, `conflicts` when the last try to adopt it was refused
  for a conflict, or `discarded`. `workspace_status` tells only the state of the
  copy, which stays `adopted` through a later attempt and becomes
  `clean_removed` with or without an adoption.
- `queue_answers` in `hello.caps`: `edit_queued`, `delete_queued`,
  `move_queued` and `send_queued_now` are answered after the new queue, with
  what became of them: accepted, or refused, as `queue_item_changed` when the
  message has another revision or left the queue. No verdict follows. Without
  it the answer comes first and only says that the request arrived;
  `queue_edit_applied` or `queue_edit_refused` follows and names the message
  but not the request, so ask for one change of a message at a time.
- `row_origins` in `hello.caps`: a row's `origin` says what it came from, in
  the attached node's own transcript. `{"message": id}` is on the `user` or
  `steer` row of the message sent with that `client_id`, and on the notice that
  says it was not taken; `{"reply": id}` is on a live reply, on the text it is
  stored as and on the tools it called itself. A row without `origin` tells
  nothing, and neither does its text: two devices can send the same words. A
  sub-agent's messages have none. The row of a message also has `turn`, the turn
  that the message started or joined, as `turn_lifecycle` names it; without it
  the host did not know. `caught_up` on a live row says that the stored
  rows hold all that came before that reply, so an earlier live reply that is
  not among them was given up. With this function `transcript_admission` is not
  sent.
- `sign_ins` in `hello.caps`: `frame: sign_in` says that somebody signed in to
  a provider account through this host. Name the account to the user and read
  the accounts again. With `known` false nobody can tell, so say that it may
  have happened. The host sends it to every such socket, also to the one whose
  user signed in, and doesn't repeat it to a socket that was closed.
- Refusal `session_unavailable` with the detail `outcome unknown; read state
  before retrying`: the request may have been done.
- `observation: agent_transcript_stream`: live text of the sub-agent whose
  transcript is open, in the fields of `transcript_stream` plus `agent`.
  Offset zero starts a live row at `row`; later text appends to it. The
  patch that saves or drops the text deletes the key. A snapshot of that
  agent drops the live row, and text still streaming starts again at offset
  zero.
- `observation: agent_activity`: replaces `live_progress` for the agents it
  names, null once a turn ended. `topology_navigator_snapshot` carries
  `live_progress` for every client. Ignore an agent the tree does not hold yet.
- Intent `mail_topology_node`: messages any agent of the attached root. A
  sub-agent takes it into its running turn or starts a new turn with it, and
  `urgent` has no effect. `client_id` is required and names the message:
  after a lost answer, send the same request again with the same `client_id`
  and it is accepted once, with `duplicate` true, for as long as the session
  exists and whatever the root does by then. `mail_refused` says why an
  agent can never run again, and `node_closed` that it was closed.
- A `notice` row in the transcript of the agent that started the sub-agent
  says what you wrote to it, and whether that agent could be told.
- In a sub-agent's transcript only a `user` or `steer` row of the user's own
  message carries `sent_at_ms`; the assignment and other agents' messages do
  not.
- Process `command` keeps the command's line breaks.

## Reading the stream

Attach starts with the newest whole-turn page (`snapshot`); rows inside a
page are in ascending transcript order. For a root attach the host waits for a
coherent viewport cut and answers `session_unavailable` if none arrives within
the readiness budget. An attach receives `backpressure` only when the attach
queue is full. Assemble all parts of a page before
applying it, then prepend each completed older page. Page totals and the
next older cursor are the same on every part; the cursor is present exactly
when `has_older` is true. The older-history cursor is opaque; repeat the
last completed page's cursor after a transport
loss only on the same reopened scope. A child attachment cannot read
through a previous root attachment's history binding. On `cursor_expired`,
reattach for a new first page. A page cuts between turns, including host-woken turns that
have no visible user prompt. If retention or import leaves older rows without
their turn facts, that prefix pages as one unit. If the runtime session is
gone, the saved history pages as one unit instead. A single row that cannot fit
a frame keeps a UTF-8 prefix and reports the omitted byte count. Read an
individual truncated row or repair its stream by
key and UTF-8 byte offset. For replay use the exact retained token, host
generation and revision; discard a stale replay, or replace the viewport on
`first_page`. Keep retained revisions and transcript content in memory only.
When a root repair cannot take a coherent history cut, the host ends that
attachment with `resync_required` rather than claim a bounded resident window
is complete. Discard the old token and attach for a fresh first page.

Stream offsets, baseline live lengths, omitted row bytes and older body
totals use UTF-8 bytes, not JavaScript string length or JSON wire size.
Integers such as `host_generation` and provisional row anchors use the
full unsigned 64-bit range and can exceed 2^53; a JavaScript client must
decode and re-encode them exactly (for example as `BigInt` or the original
text), never as `Number`. One frame is at most 16 MiB of JSON, and one
snapshot row is at most 8 MiB of encoded JSON.
Assistant and reasoning deltas have the same shape; the row's type comes
from its baseline or opening patch, before the host streams that row.
The root gives each contiguous assistant or reasoning run a new provisional
key. A patch settles preceding appends before opening another run; canonical
rows replace provisional keys when the host publishes the settled view.
For each live row, drop deltas wholly before the current byte length and
apply only the suffix of an overlapping delta, starting at the client's
current byte length, not the delta's start. Both offsets are UTF-8 scalar
boundaries. Repair a gap with `read_transcript_row` at the first missing
byte. That answer is addressed to the request, not a baseline or a new
transcript revision.
Its `end` is exclusive, and `last` means the slice reaches the end available
at read time, not that the row has stopped streaming. A non-boundary or
out-of-range offset is malformed; a provisional row no longer in the scope
returns `cursor_expired`. Use the settled key for omitted history after
replacement. The live assistant preview stops at a snapshot-row-safe prefix;
subsequent appends never move its start or skip to a later suffix.
The row read returns a slice of the same rendered body whose bytes were
counted; row metadata stays in the page. The resident reader caps body
slices at 64 KiB; the durable reader budgets the encoded response at
256 KiB. Request the next slice at `end` until `last` instead of inferring
the end from how many bytes arrived. An attachment status report is sent
every 10 seconds while its values are changing and on request.
`seq_gaps` counts sender-visible sequence discontinuities, not losses
detected only by the client. Queue bytes and length are current gauges;
the other four fields are cumulative for the attachment. A
sub-agent's text streams only on a connection whose `welcome` answered
`agent_updates`;
on any other its transcript advances through patches and baselines.
`since` is host Unix seconds in UTC; `seconds_remaining` is an advisory
monotonic duration. Show `interrupted_by_upgrade` quietly. Preserve missing
money and unknown cost separately from measured zero. Do not retry a draft
automatically after a lost response; a `blob_refused` is an explicit
not-admitted outcome for the named blob, not a draft verdict.

Runner reconciliation uses `phase: reconcile` with one of `store`,
`obsolete_lines`, `terminals`, `jobs`, `stops` or `foreground` as its
`subphase`. Progress, directory status and placement refusals share the
same phase vocabulary. A broad workspace refusal preserves its timeout fact
with `phase: reconcile` and no `subphase` when no precise step is known.
Directory `live_work.children` counts pending, running
and sealing descendants, excluding parked children, and interrupted
descendants with automatic continuations. `held_children` counts only
owner-loss holds waiting for consent, not also in `children`.
`processes` counts running and stopping process views.

Console and attached allowance views use the same provider amounts. The host
converts reported cents exactly and rounds decimal credits to the nearest
micro-unit, with ties away from zero. Amounts outside the signed range are
refused, not saturated. Percentage readings are unchanged.
The OpenRouter key-limit meter cannot distinguish a null cap (no cap)
from an unreported cap, and its money entries do not carry the reset cadence
or whether BYOK spend counts against the limit. Leave those facts unknown
rather than inferring them from the amounts.

For a host-local Changes request, a known Git version mismatch returns
`vcs_unsupported_version` with `found` and `required`. A paired runner's
Git version mismatch instead returns `workspace_read_failed` with
`cause: "vcs_unavailable"` and neither version field. Runner protocol 9 has
no compatible field for the version evidence, and the host does not substitute
its own Git version.

A planned stop emits `stopping` with reason `shutdown` and no active
countdown. A starting host answers Welcome before its startup inventories
complete: a connection admitted then receives `starting` with reason
`startup`, and `running` with reason `startup` once they complete. Until
then a root attach answers a read-only saved first page, and opens, prompts
and new sessions are refused with placement `runner_unreachable`, phase
`reconcile`. After `running` the host opens the session and sends `moved`;
reattach to the named node for a live attachment (`retry_attach` also works). A
connection admitted after the start completed receives no startup notice.
Other phases and reasons remain decodable but are reserved and are not
emitted, including `draining`, `restarting` and the paired upgrade reasons.
A bridge that cannot reach Welcome uses the typed discovery refusal.

Codex template writes use `{"field":"service_tier","value":"fast"}` or
`"ultrafast"`; `null` removes the named tier for Standard. Template reads,
template readiness and profile roles carry the same nullable `service_tier`
instead of the legacy Fast projection. Profile differences name the exact
session tier in `root_service_tier`.

`templates_list` is a definition read: each summary has
`readiness: {"state":"not_evaluated"}`. Use the `template_readiness`
observation at session open or after RefreshTemplates for evaluated readiness:
`ready` or `not_ready` with a reason.

Every attachment baseline includes `session_usage`, and a change of it alone
is sent alone. It is a state: the recorded
usage of the attached agent and each agent below it, in tree order, and
their sum, from the terminals of finished turns. Token counts are
provider-reported subtotals. `cost_micros` is USD micro-units summed over
`costed_turns`: null when no turn reported a cost, and a lower bound when
fewer turns than `turns` did. An agent's optional `last_turn` has the marks
of its last finished turn in order, each a `phase`, `at_ms` in Unix
milliseconds and an optional `detail` (the tool, or the account budget a
request waited on), and `elided`, the marks dropped after the first 8.

While the attached turn's model request waits for a slot in its account's
request budget, the host sends `model_request_queued`, with an empty `slots`
when the gateway names no budget, and `model_request_started` once the
request goes on. Show the turn as waiting, not thinking, until then or
until the turn ends.

The root attachment snapshot includes the current `session_profile` state.
The host publishes it again after a profile switch lands, without a
`list_profiles` request.
Profile roles carry the exact template name in `template`; `label` is
for display and may omit the profile prefix. A session root with no
recorded template carries null.

`templates_get` keeps the declared extras in `tools`. The separate
`resolved_tools` list contains up to 128 model-visible names with an origin
of `core` or `template_extra`, compiled at the template's declared access
ceiling and composition. For programmatic composition this is the callable
menu inside the program. The definition read classifies native code mode
from static provider and model information, not an authenticated catalog.
It does not apply catalog-based refusals, so a menu can be present even when
the runtime would refuse the binding. MCP listings, workspace skills and
topology grants are resolved only at runtime and aren't included. A menu
that cannot be compiled from the definition is empty with a
`tool_resolution_unavailable` diagnostic.

The directory uses the latest retained assistant prose, or the latest
retained user prompt if there is no assistant prose. The host redacts the
preview, folds it to one plain-text line, and cuts at a UTF-8 boundary.
Costs are measured USD micro-units: a root with unproven coverage is unknown,
and an incomplete tree may report the known subtotal. Coverage depends on
matching terminal records, attribution and retained evidence, not just the
presence of a reported price.

Both list and watch rows include `superseded_by`. A predecessor with a
published same-node switch or rebind names the session its node now opens.
Other rows carry null. If the successor lookup fails, the row also carries
null: the host logs the failure once per directory worker and does not guess
a redirect.
