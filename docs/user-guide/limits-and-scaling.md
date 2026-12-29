# Limits and scaling

This page collects the numbers that bound how much work one host, gateway
account and runner take on at once, and what an agent does when it reaches
one. Each number comes from the code that enforces it.

## Session directory

One `list` or `watch` frame can hold 1 MiB, roughly 1,000 to 1,600 sessions
depending on entry size. Archived sessions count only with `include_archived`.
This limit never blocks session creation or caps storage. If the result is too
large, filter it, use `session_lookup` for one session, or delete sessions you
no longer need.

## Agent trees

A session freezes its tree bounds from the settings document's
`orchestration` object when it is created
([configuration](configuration.md)).

| Bound | Range | Default |
| --- | --- | --- |
| `max_depth`: how far below the root agents may spawn (root at depth 0) | 1 to 4 | 1 |
| `max_children`: direct children one agent holds that are not closed | 1 to 64 | 8 |
| `max_nodes`: agents in the tree that are not closed, root included | 1 to 65 | 32 |

A tree also holds at most 64 spawns that are admitted but not yet started,
so one batch can start a full row of children, and one root prompt opens at
most 64 attempts across every agent in its tree (a tree can be bound up to
256).

A client gets the whole tree in one frame. A tree over 512 KiB is sent without
prompts and with descriptions cut to 256 bytes, then without agents that
finished: closed ones first, then completed ones, then those that failed or
were interrupted, each the earliest to end first. At least several hundred
agents fit. The root and agents still at work are always sent.

## Gateway accounts

The gateway runs at most `max_inflight_per_account` model relays at once for
each account: 1 to 64 in `gateway.toml`, default 16. The production
deployment sets 64. A relay that finds its account full waits in ticket
order for up to 20 seconds, then is refused `busy`; its ticket keeps its
place for 10 seconds, so asking again with the same operation does not lose
its turn. An account holds at most
`min(max_inflight_per_account, max_inflight_per_caller / 4)` relays waiting
(`max_inflight_per_caller` defaults to 128) and 64 MiB of their request
bodies.

A hosted line refused `busy` asks again after the gateway's advice, at most
10 seconds and at least 1 second after its last ask. Nothing was sent
upstream, and that time is parked: it does not count against the model start
bound below.

## Provider rate limits and usage

Each model call makes at most 4 requests to the provider. A rate limit's
`Retry-After` is honored as given up to 60 seconds; without one, the wait
doubles from 1 second with jitter. One call waits at most 2 minutes in
total. A provider that rate-limits for 30 seconds and says so is ridden out;
one that asks for longer than the wait budget left, such as 3 minutes, fails
the call at once with the `advice_beyond_budget` reason instead of waiting.
An exhausted usage limit or quota (`usage_limit_reached`,
`insufficient_quota` and the like) is never retried: the call fails at once
and the turn reports it. A client that supports it can then ask the host to
send the stopped request again when the limit resets, or move the session to
another account of the same provider. Running sub-agents stay on their
account. `plak` offers neither yet, and the host never does either by itself.

## Model start bound

A model call must start answering within 300 seconds. Time spent waiting for
a request slot or parked on a busy gateway does not count.

## Commands on the runner

A `bash` command without a `timeout` runs in the foreground for 30 seconds,
then continues in the background and reports its completion to the line;
`process_wait` waits for it and `process_stop` stops it. Any command stops at
the hard runtime cap of 10 hours. One runner runs at most 128 processes at
once across all its lines. A line holds its runner jobs under an owner lease
of 300 seconds, which it renews while a turn or runner call is unsettled.

## Agent start-up under bursts

Every running line holds one relay channel to its runner. A runner serves
128 channels by default (`PLAK_RUNNER_EDGE_CHANNELS`, 1 to 128) and declares
that number to the relay, which admits the lower of it and its own
`MAX_CHANNELS` (default 128, up to 256). The relay counts a runner built
before the declaration as 32. [Runners](runners.md) covers the settings.

When more agents start or take their next turn at once than their runner
has free channels, the extra lines are refused a channel at once. Each
waits on a 1-second pace, logs `line configure: waiting for a free channel
on the line's runner` (`line open:` when it reopens its session for a later
turn), and tells its session once that it is waiting. A line gives its
channel back 2 seconds after its turn ends unless a next turn or a runner
call is still unsettled or a background command it started still runs,
which holds the channel until the command ends. The channel goes back on
that schedule even while a root agent stays warm: on Cloudflare its session
stays in memory for `LINE_WARM_MS` after the turn, 10 minutes by default, so
a follow-up within that time skips the seconds of setting it up again and
starts at once, taking its channel back while its model call runs. If the
runner has no free channel then, the follow-up still starts, and its
commands and file tools wait for a channel on the same pace. Spawned agents, and agents waiting
on a retry or a channel, are released at once. Waiting lines start as earlier turns finish,
in roughly one turn's time. The wait happens before the agent's first model
call, so it does not count against the 300-second start bound. It lasts as
long as every channel stays in use.

`plak machines` prints each online runner's channels in use against its
cap, such as `channels 12/128`, and `GET /api/runners/status` returns them as
`channels` and `channel_cap`. It also prints what the runner last reported
of its machine, about once a minute: the jobs running on it, its one-minute
load average and memory in use, such as `jobs 3  load 2.10  mem 11.4/16.0
GiB`. A busy machine answers slowly whatever the host does. A runner or relay
older than the report shows none.
