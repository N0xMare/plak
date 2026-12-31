# The `plak` command line

`plak` drives sessions on a Plak host from a shell, a script or an agent. It
speaks wire protocol 14 like any other client (see [Integrating](integrating.md))
and covers the commands below; it has no command for call detail, attachment
status, releasing a session or stopping its processes alone. Its output is
short by default: `plak run`, `plak send` and `plak wait` print only the
answer of the prompt's own turn on stdout.

## Install

`install.sh` installs `plak` beside `plak-gateway` and `plak-runner`; see
[Getting started](getting-started.md#install-the-executables). To build it
from a checkout instead:

```sh
cargo install --locked --path bin/plak
```

When you update, update the host first and then `plak`. A new `plak` still
delivers prompts to an older host, but that host may be too old to tell what
became of them: `run` and `send` then exit 7 at once and say that updating the
host fixes it.

## Configure a host

Hosts live in `~/.config/plak/config.toml` (or `$XDG_CONFIG_HOME/plak/`, or
the file `$PLAK_CONFIG` names). `plak host add` writes it with mode `0600`.
A host can carry a default machine, workspace and profile, so the common
call is `plak run "prompt"`.

For a native [`plak-host`](self-hosting.md), use a `user` bearer token in a
`0600` file (or local `workerd`'s `browser-token`):

```sh
plak host add home https://host.tailnet.ts.net \
    --bearer-file ~/.config/plak/home.token \
    --machine build --workspace /home/me/dev/app --profile main --default
plak status
```

For a Cloudflare host, use an Access service token: its client ID and secret
on two lines of a `0600` file given with `--access-file`, or, for a host added
with `--access-env`, in `PLAK_ACCESS_CLIENT_ID` and `PLAK_ACCESS_CLIENT_SECRET`. The host admits a
service token as a browser principal only when the deployment names it in
`ACCESS_BROWSER_SERVICE_CLIENT_ID`
(see [Configuration](configuration.md#deployment-variables)). The principal is
then `service:<client id>`, and the settings document must list it.

The owner's commands, `plak export`, `plak export-all`, `plak import`,
`plak import-all` and `plak diagnostics`,
use the owner's credential from `--admin-file`: a native `plak-host` `owner`
token (or local `workerd`'s `owner-token`) on one line, or the owner's Access
service token ID and secret on two lines.

`plak` refuses a credential file that others can read, a host URL with a
user name or password, and plain `http` to anything but a loopback address. `plak host ls`,
`plak host use NAME` and `plak host rm NAME` manage the list; `--host NAME`
picks one for a single command.

## Run a prompt

```sh
answer=$(plak run "run the tests and summarize failures")
plak run --machine build --workspace /src/app --profile main - < prompt.txt
plak run --detach "long task"      # prints the session ID once the turn is admitted
plak send 9f2c "now add a test"    # SESSION is an ID, a unique prefix or --last
plak send 9f2c --queue "then update the changelog"
plak send 9f2c --steer "skip the slow suite"
plak wait 9f2c --timeout 30m
```

`run` creates a session, sends the prompt and waits for the root turn to end.
`--template T --model ACCOUNT=MODEL` replaces a profile,
`--account KIND=ACCOUNT` chooses an account, `--image FILE` attaches an image,
`--title` names the session and `--rm` deletes it once the turn ends,
however it ends. `--request-id UUID` makes only session creation idempotent.
Rerunning `run` with the same ID can submit the prompt again.

`new` and `run` exit 7 when the host has not finished the session within a few
seconds. The session may exist already. The message gives the
`--request-id UUID` that asks for the same session again; without it the
command makes another. `fork` exits 7 too and has no such ID: look in
`plak ls` before you fork again.

A plain `send` to a busy session exits 3 without sending anything; `--queue`
and `--steer` wait for the turn the prompt joins. A prompt the session
refuses before its turn starts exits 3 with the host's notice.

`wait` on an idle session reports how the last turn ended as its rows show
it: an interruption exits 4, and an error notice or a turn that ended needing
recovery exits 1. Anything else exits 0. A prompt that was refused started no
turn, so it changes nothing here. A session with a prompt that the host cannot
start yet is not idle: `wait` follows that prompt, and exits as `run` does for
its turn, with 3 when it was refused and 4 when it was withdrawn.

The answer of a turn that did not complete is the last text the model wrote in
it, which can be half a reply. The exit code and `outcome` say so.

Progress (each tool call, each subagent event, and a model request waiting for
an account slot) goes to stderr only on a terminal or with `-v`. A prompt that
the host cannot start yet, such as one on an account that nobody signed in to,
is always told there, once for each reason, with the command that helps, by
`run --detach` and `wait` too. `plak` waits on, and `plak interrupt` withdraws
the prompt. After a sign-in from the app the prompt starts by itself. The host
does not hear of `plak-gateway login`: withdraw the prompt after it and send it
again, or it can take up to an hour to start. If the connection drops while
`plak` waits, it attaches again and reports what the transcript shows without
resending the prompt. If delivery is uncertain and `plak` cannot reconnect, it
exits 7. It also exits 7 when the host does not say what became of the prompt:
a host [too old for this `plak`](#install) never does, and `plak` gives up
after 30 seconds when another device deleted a queued prompt, or when the
session is idle and the host could not tell whose message a row is. Check `plak
log` before retrying.

`--last` names the most recently active unarchived session. The directory
orders sessions by their last change, to the second.

## Read a transcript

```sh
plak log 9f2c                      # the last turn, one line per tool call
plak log 9f2c --full               # every turn, with tool detail and thinking
plak log 9f2c --since 12:runtime:0 --max-bytes 20000
plak log 9f2c --agent a1 -f        # a subagent's transcript, followed
```

Row keys come from `--json` output.

## Everything else

| Command | What it does |
| --- | --- |
| `plak new [--title T]` | Create a session and print its ID |
| `plak ls [--all] [--watch]` | List sessions and their activity |
| `plak show SESSION [--timing]` | State, machine, workspace, profile, queue, agents and recorded usage; `--timing` prints each agent's last turn |
| `plak interrupt SESSION` | Interrupt the root turn and wait up to 30 s for it to end |
| `plak stop SESSION` | Stop the turn, its processes and its subagents |
| `plak compact SESSION` | Compact an idle session's history |
| `plak fork SESSION` | Copy an idle session into a new one and print its ID |
| `plak rename SESSION [--title T]` | Set or clear the title |
| `plak archive SESSION [--undo]` | Archive or restore |
| `plak rm SESSION [--wait]` | Delete; `--wait` retries while the session is busy |
| `plak queue SESSION [ls\|edit ID TEXT\|mv ID POS\|rm ID\|send-now ID]` | Read and edit queued follow-ups |
| `plak agents SESSION [interrupt\|close NODE\|mail NODE MESSAGE]` | The agent tree and its controls; `root` names the root |
| `plak machines [dirs MACHINE [PATH]]` | Paired machines and presence, or directories to pick a workspace from |
| `plak profiles` | Profiles, templates and accounts a new session can use |
| `plak accounts [refresh [ACCOUNT]]` | Gateway account readiness and allowance |
| `plak settings get`, `plak settings put FILE [--preserve-principals]` | The settings document; `put` takes what `get` prints and is refused if the revision moved; `--preserve-principals` keeps the target host's `principals` and pushes against its current revision (accepting either a `get` envelope or a raw settings JSON object) |
| `plak status` | Host protocol and build, gateway readiness and machine presence |
| `plak diagnostics` | Owner: build, protocols, gateway, machines with roots, and every session's state and undelivered requests |
| `plak export SESSION -o FILE` | Owner: write an idle session's backup to a new `0600` file |
| `plak export-all DIR [--include-archived \| --active-only] [--skip-busy] [--force]` | Owner: save settings and all settled sessions (archived included by default) with a checksummed `manifest.json` |
| `plak import FILE [--adopt]` | Owner: restore a backup (up to 32 MiB) as a new session; `--adopt` rebinds a cross-home backup to the target home's paired runner (matched by name) and latest settings revision |
| `plak import-all DIR [--skip-settings \| --overwrite-settings] [--preserve-principals] [--adopt] [--dry-run]` | Owner: verify archive checksums offline, push settings, restore sessions as new sessions and reapply titles/archive state |
| `plak wire schema` | The protocol 14 JSON Schema of this build |
| `plak skill` | The agent skill that matches this build |
| `plak mcp` | Serve sessions to an agent as MCP tools on stdio; see below |

A backup keeps the root conversation, the session's binding, machine,
workspace and transcript. It omits subagents, their conversations, the queue
and the title. By default, only the original home can restore it, with the same
machine paired under the same name and the workspace still allowed. Pass
`--adopt` (`POST /admin/import/adopt`) to restore a backup into a different
home: the target home must already have settings pushed and a runner paired
under the same name that still consents to the workspace root; the session's
`runner_id` is rebound to that paired machine and its `settings_revision` to
the target home's latest revision while preserving the frozen binding and seed
commitment.

**Exports do not pin settings revisions.** Deleting the last tree on an old
revision prunes that revision, so Home refuses the import. Verify the restore
before deleting the last tree that keeps the revision alive.

`plak import` prints the new session ID and exits 0. When the host does not
list the session yet, it exits 7 and warns with the tree ID (`pending` with
`tree_id` in JSON). The session may exist already, and importing twice creates
two, so do not repeat the import. The session's line in `plak ls --json` has
the same `tree_id` once the host lists it.

### Fleet migration

To migrate owner settings and settled sessions from one host to another
(initialized with the same Home UUID and paired with the same runner machine
names):

```sh
plak --host old export-all ./fleet-backup
plak --host new import-all ./fleet-backup --dry-run
plak --host new import-all ./fleet-backup
```

To migrate into a host with a **different** Home UUID, different runner machine
IDs (sharing the same runner names) or different existing principals:

```sh
plak --host old export-all ./fleet-backup
plak --host new import-all ./fleet-backup --preserve-principals --adopt --dry-run
plak --host new import-all ./fleet-backup --preserve-principals --adopt
```

`export-all` refuses busy sessions unless `--skip-busy` is passed (which
records skipped IDs in `manifest.json`), includes archived sessions unless
`--active-only` is set, and refuses a nonempty directory without `--force`.
`import-all` verifies every SHA-256 checksum offline before contacting the
target host, refuses to overwrite existing target settings unless
`--overwrite-settings`, `--preserve-principals` or `--skip-settings` is passed
(`--preserve-principals` replaces everything except the target host's existing
`principals` under `If-Match` CAS, refusing if the target has no settings yet),
and reapplies each created session's title and archive state over wire
protocol 14. Pass `--adopt` to rebind sessions exported from another home onto
the target home's paired runners (matched by name) and latest settings
revision. If an older fleet archive's `settings.json` carries retired built-in
Amp `line_tools` fields, do not edit `settings.json` inside the archive (that
breaks `manifest.json`'s `settings_sha256` checksum); publish sanitized
settings separately (`PUT /admin/settings` or your settings sync) and run
`plak import-all --skip-settings --adopt` to rebind and restore sessions onto
target settings.

When the host does not list one of the sessions yet, `import-all` goes on with
the others, reports every result and exits 7. It warns with that session's tree
ID, which finds it in `plak ls --json` as after `plak import`. **Do not run
`import-all` again**: it would import every session a second time. The title and
archived state of such a session are not restored, so set them with
`plak rename` and `plak archive`.

The host sends a session's queue, empty or not, when a client attaches, so
`plak queue` answers at once.

`plak agents` and `plak show` print each subagent's lifecycle status, such
as `running` or `completed`, and the root's turn activity, `busy` or `idle`:
the root's lifecycle status stays `running` while its tree is open. With
`--json`, `state` is the lifecycle status for every agent and `active_turn`
says whether it holds a turn.

Both print the tokens and cost each agent's finished turns reported, and
`plak show` their sum for the session. A cost no turn reported is printed as
not reported and is null in `--json`, never `$0`; a cost only some turns
reported is a lower bound. `plak show` says `waiting for an account slot`
while the root turn's model request waits for the gateway's per-account
limit, and `--json` has `waiting_for_slot`.

`plak show --timing SESSION` prints, for each agent, when each phase of its
last finished turn happened, as milliseconds from the first: the line took
the prompt (`admitted`), waited for a runner channel (`runner_wait`) or a
configure retry, `configured`, which says `warm` when the agent's session was
still open from its last turn, else how long setting it up took, such as
`tools=3ms settings=12ms route=2410ms open=620ms` (`create` or `seed` for a
new session, `catalog` and `mcp` when it read them), and for each model
request `model_started`, `model_queued` and `model_dispatched` around a wait
for an account slot,
`first_token` and `model_ended`, then each tool call's start and end and
`turn_ended`. A mark that ends a wait, request or tool call also prints how
long it took when its start is known: not when the start was among the
dropped marks, nor for overlapping calls of one tool until they all end.
`--json` prints the recorded marks with their Unix
milliseconds. A turn keeps its first 8 and latest marks, at most 64, and
says how many it dropped; a line that restarted during the turn times it
from the restart. The last model request's own end can be missing when the
turn ended first; `turn_ended` bounds it.

```text
agent 3b67ab1c-5aad-404a-a97b-c108472a9c4e
  +     0 ms  admitted
  +   415 ms  configured tools=2ms settings=9ms route=301ms open=96ms  (415 ms)
  +   520 ms  model_started
  +   603 ms  first_token  (83 ms)
  +   657 ms  model_ended  (137 ms)
  +   657 ms  tool_started bash
  +   715 ms  tool_ended bash  (58 ms)
  +   774 ms  model_started
  +   809 ms  first_token  (35 ms)
  +   848 ms  turn_ended  (848 ms)
```

## Serve an agent over MCP

`plak mcp` is an MCP server on stdin and stdout for an agent that drives
Plak through tools instead of a shell. It reads the same configuration as
the other commands, so with a default machine, workspace and profile a run
needs only a prompt; `--host NAME` picks another host.

```sh
claude mcp add plak -- plak mcp
amp mcp add plak -- plak mcp
codex mcp add plak -- plak mcp
```

| Tool | Arguments | Returns |
| --- | --- | --- |
| `plak_run` | `prompt`, `machine`, `workspace` or `project`, `title` (1–128 chars), `profile` or `template` and `model`, `accounts` (`["KIND=ACCOUNT"]` or `{"KIND": "ACCOUNT"}`), `images`, `wait_seconds` (integer 0–50) | `session` and `state`; when `idle`, `outcome` and `text`. A project's default profile wins over the host default when `profile` and `template` are omitted |
| `plak_send` | `session`, `prompt`, `mode` (`prompt`, `queue`, `steer`, root only), `agent` (subagent ID, not root; omit `mode`), `wait_seconds` (integer 0–50) | The same for root prompts; with `agent`, `{session, agent, state: "mailed"}` (steers a running subagent or starts a new turn once finished). A refusal is an error and nothing was sent |
| `plak_wait` | `session` or `sessions` (1–10 IDs/prefixes) + `wait_for` (`any`, `all`), `timeout_seconds` (integer 0–50) | Single: `running` (with `waiting` when blocked) or `idle` with `outcome` and `text`. Multi: `{settled, running, timed_out, errors?, waiting?}` bounded to 20 KB |
| `plak_read` | `session`, `since`, `agent`, `detail` (`summary`, `full`) | Up to 20 KB of transcript lines, and `next` to page on from |
| `plak_inspect` | `session`, `include` (`["agents", "processes", "changes"]`), `diff_path` | Read-only snapshot of live agents, background processes, changed files and optional bounded unified diff (synthetic for untracked UTF-8 files), at most 20 KB |
| `plak_list` | `include_archived`, `machine`, `active_only` | Up to 50 sessions with activity, machine, workspace, title and directory `live_work` counts (`active_only` checks directory activity and live children; use `plak_inspect` for live background processes) |
| `plak_stop` | `session`, `mode` (`interrupt`, `stop`, `archive`) | `{session, state}` (`idle` after interrupt/stop waiting up to 30 s, or `archived` with `archived: true` after best-effort prechecks for active turns, children, waiting prompts and background processes) |
| `plak_catalog` | none | The host's defaults, machines with presence and roots, profiles, templates, account readiness and stored `projects` (when present) |

A tool call never waits longer than 50 seconds, because MCP clients
commonly end a call after 60. When the wait runs out it returns `"state":
"running"`, which means ask again: the agent calls `plak_wait` until it reads
`idle`. With `sessions`, `plak_wait` watches 1 to 10 sessions concurrently
until `"any"` (default) or `"all"` settle. The last turn can be over by then,
because a wait makes sure that no queued prompt follows.
`wait_seconds: 0` returns once the turn is admitted. `plak_read` without
`since` shows the last turn; `since: "start"` and then each result's `next`
page forward through the whole transcript.

A failed call is one line with `isError` set: what failed, the host's
refusal name, and the tool to try next. The server never sends a prompt
twice. After a dropped connection it attaches again and reports what the
transcript shows, and a prompt whose delivery is unknown says not to resend
it. Delete, unarchive, rename, settings and account refresh are commands only.

## Output and exit codes

`--json` writes one compact JSON object per line. Transcript rows are the
wire's own rows, inside `{"type": "row", "key", "row"}`. A run ends with
`{"type": "result", "session", "outcome", "text", "answer_error", "duration_ms"}`.
When the turn ended but its answer could not be read, `text` is null,
`answer_error` says why, stderr has one line naming `plak log SESSION`, and
the exit code is still the turn's own. When the host does not say what became
of the prompt, `outcome` is `unknown` and the `error` object below says why.

A host newer than `plak` may send a message that `plak` cannot read. It skips
the message and says so once on stderr, because `plak` may need an update.
When it was, or may have been, the latest snapshot of a turn's transcript, the
answer counts as unread.

A failure is one line on stderr: what failed, the host's refusal name when it
refused, and the command to try next. With `--json` it is also a
`{"type": "error", "exit", "refusal", "message", "hint"}` object on stdout.

| Exit code | Meaning |
| --- | --- |
| 0 | The root turn completed, or the command succeeded |
| 1 | The turn ended in an error |
| 2 | Bad arguments, or no such session |
| 3 | The host refused the request |
| 4 | The turn was interrupted or stopped |
| 5 | `--timeout` passed, or a queue, attach or interrupt wait timed out; running out of time stops nothing in the session, whose ID is printed. Also when the host did not answer a request within 60 seconds |
| 6 | Could not connect or authenticate; nothing was sent |
| 7 | Outcome unknown: the prompt may have been delivered, or the host does not say how it ended; do not resend it, read `plak log SESSION`. Also when a new session, a fork or an import may exist already |
