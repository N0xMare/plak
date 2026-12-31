---
name: plak
description: Drive sessions on a Plak host with the plak command line - run a prompt on a paired machine, send follow-ups, wait for answers and read transcripts.
---

# plak

`plak` runs agent turns in sessions on a Plak host's paired machines. Hosts
and their default machine, workspace and profile live in
`~/.config/plak/config.toml` (`plak host ls`); `--host NAME` picks another.

## Core commands

```sh
plak run "fix the build"                         # new session, prompt, wait, print the answer
plak run --machine build --workspace /src/app --profile main "prompt"
plak run --detach "long task"                    # print the session ID once admitted
plak send SESSION "follow-up"                    # SESSION: ID, unique prefix or --last
plak send SESSION --queue "after this turn"      # or --steer to redirect the current turn
plak wait SESSION --timeout 30m                  # wait for idle, print the last answer
plak log SESSION                                 # last turn, one line per tool call
plak ls; plak show SESSION; plak interrupt SESSION; plak stop SESSION
plak machines; plak machines dirs MACHINE [PATH]; plak profiles; plak accounts
```

Only the answer goes to stdout; add `--json` for one JSON object per line.

## Exit codes

| Code | Meaning | Next step |
| --- | --- | --- |
| 0 | Completed | Read stdout |
| 1 | The turn ended with an error notice | `plak log SESSION` |
| 2 | Usage error | Fix the arguments |
| 3 | The host refused; nothing was sent | Follow the printed hint |
| 4 | The turn was interrupted | `plak log SESSION` |
| 5 | Timed out waiting; the turn may still run | `plak wait SESSION` |
| 6 | Could not connect or authenticate | `plak status` |
| 7 | Outcome unknown: the prompt may have been delivered | `plak log SESSION` |

**Never resend a prompt after exit 5 or 7.** The prompt reached the host and
its turn may be running or done: read `plak wait SESSION` or
`plak log SESSION` instead. Exit 6 means the connection failed before the
prompt was delivered; check `plak status`, and `plak ls` when in doubt,
before trying again. When exit 7 names a `--request-id`, no prompt was sent:
repeat the command with that ID, and it uses the session it may have made. A
plain `send` to a busy session exits 3 without sending: wait, or use `--queue`
or `--steer`.

## Transcripts

`plak log SESSION` prints the last turn; `--full` every turn with tool
detail. Page with `--since KEY --max-bytes N`, taking row keys from `--json`
output. `--agent ID` reads a subagent, and `-f` follows.

## Accounts

A template names an account kind, and the session uses that kind's default
account. Choose another per session with `--account KIND=ACCOUNT`, such as
`--account claude=claude/work`; `plak accounts` lists accounts and their
readiness. A refusal `account_choice_required` or `account_choice_invalid`
means the session needs a valid choice.

## MCP

An agent that takes tools instead of a shell can run `plak mcp`, an MCP
server with eight tools: `plak_run` (with optional `title`, `project` or
`workspace`, and `accounts` as `["KIND=ACCOUNT"]`), `plak_send` (root
prompt/queue/steer, or `agent` without `mode` to mail a subagent), `plak_wait`
(one `session`, or 1–10 `sessions` with `wait_for` `"any"` or `"all"`),
`plak_read`, `plak_inspect` (agents, background processes, workspace changes
and `diff_path`), `plak_list` (with `machine` and directory `active_only`
filters), `plak_stop` (`interrupt`, `stop` or `archive`) and `plak_catalog`
(including `projects`). A call waits at most 50 s; while `state` is `running`,
call `plak_wait`. `plak_read` pages forward with its `next` key. The no-resend
rule is the same.
