# Providers and accounts

## Accounts

| Account | How you connect | Notes |
| --- | --- | --- |
| `codex` | `plakd login codex` | ChatGPT / Codex subscription |
| `grok` | `plakd login grok` | SuperGrok subscription. Also answers to `supergrok` |
| `claude` | `plakd login claude` | Claude subscription |
| `openrouter` | `plakd key set openrouter` | OpenRouter API key |
| `openai` | `plakd key set openai` | Direct OpenAI API |
| `anthropic` | `plakd key set anthropic` | Direct Anthropic API |
| `xai-api` | `plakd key set xai-api` | Direct xAI API; uses the `xai` key slot |

Subscription and API accounts have separate credentials and billing.
Use `grok` for the SuperGrok subscription and `xai-api` for separately billed
API sessions. The ambiguous bare spelling `xai` is refused.

Every vertical also accepts a local name, for example `claude/work`, `codex/work`,
`grok/work` or `openai/work`. Names use lowercase letters, digits and hyphens,
start with a letter, and have at most 32 characters; `default` is reserved.
Log in or set a key with the full reference, then use the same reference on
status, refresh, logout and models, or as `run|agent|usage --account <ref>`.
Each reference selects only its own credential: no balancing, fallback or
environment-key lookup for named API keys. Bare references retain their defaults.
Usage stays separate even when two slots authenticate as the same upstream
account; login warns that those upstream limits are shared. Provider-reported
email remains a detail line, never the account selector.

`plakd accounts list` lists local selections. `plakd accounts rm claude/work`
removes an already signed-out named slot; a signed-in or busy slot refuses,
without logging out or revoking remotely. Log out explicitly first. API account
removal clears that named key. Removal asks for the exact reference unless
`--yes` is supplied. Defaults cannot be removed; use logout or key clear.

Claude subscription, Anthropic API and OpenRouter Messages retain cited answer
text and source metadata, including citations received across stream deltas.
Required native citation tokens survive compatible replay. Unfamiliar
informational blocks are skipped with a counted notice rather than failing the
turn. Unknown tool-related or incomplete signed content still refuses when it
cannot be continued faithfully; this does not enable additional hosted tools.

Login and key entry use the operator CLI or the host's confirmed Accounts
operations. Usage reads do not renew expired credentials. Run
`plakd refresh <account>` when a subscription token needs refresh, then
`plakd usage --account <account>`. Catalogs, readiness and credential writes
remain service-owned; only the separate [credential gateway](gateway.md)
resolves and stores provider credentials.

For a profile default, materialize its agent
templates under the host home's `agents/` directory, then edit `[root] agent`
and `[roster] working_set` in its `config.toml` to name those templates. A
profile ID is not a template name: neither `root.profile` nor substituting
that ID into `root.agent` selects a profile. This affects new sessions only.
For example, after creating the four `claude-default-*.toml` template files
under `agents/`, the selection is:

```toml
[root]
agent = "claude-default-root"
[roster]
working_set = ["claude-default-worker", "claude-default-reviewer", "claude-default-researcher"]
```

Template file creation is separate; setting these pointers does not extract
the built-in profile. See [writing a template](configuration.md#write-a-template).

API-key variables in the gateway's environment override stored key files. In particular,
`OPENROUTER_API_KEY` wins over the OpenRouter key file even if the variable's
key is invalid. Usage names that variable or the file's `sha256:` fingerprint,
never a key prefix or suffix. To return to a stored key, run
remove `OPENROUTER_API_KEY` from the gateway's environment and restart the
gateway. An unset in another shell does not change a running service.

Claude OAuth is a first-class account route. Sonnet 5 and Sonnet 5.5 have
live CLI and JSONL evidence; Opus 5.5 also has a high-context profile-fork check. None of this is release qualification; the
[live status](../../tests/live/STATUS.md) records the current state. Sonnet 5.5
offers low–max effort; its multi-turn thinking replay has not been separately
qualified.
Haiku 5.5 (`claude-haiku-5-5`) is enrolled on Claude OAuth only, with that
same low–max effort and the shared 1,000,000/128,000 window. It has no live
acceptance yet. Disabled thinking is refused before dispatch. Forced tool choice is admitted
and unqualified: Claude Code demotes it to auto while thinking is active.
The OAuth
inference request uses the pinned Claude Code 2.1.336 client identity,
headers, system identity text and billing attestation, including Claude Code's
per-turn prompt and turn numbers and its previous-response diagnostics. The beta header and
`max_tokens` follow the selected model. An OAuth request sends the
`clear_thinking_20251015` context-management edit when thinking is enabled
or adaptive, and omits it when reasoning is disabled.
Claude sessions see
Claude Code's native tools `Bash`, `Read`, `Edit`, `Write` and `TaskStop`;
search runs through the shell, so the host needs `grep`, `rg` or `find`.
`Read` returns a PNG, JPEG, GIF or WebP as an image when the model accepts
image input. A model that cannot accept the image is refused by name. Codex
sessions also have `view_image`, one workspace image and nothing else. The separately billed
`anthropic` API-key route does not use that OAuth identity.

## OAuth

`plakd login <account>` presents the challenge from the gateway and can open a
browser on the CLI machine. Use `--remote` for a headless CLI.

- **Codex** uses a device code. plakd prints a verification URL and a one-time
  code; open the URL in a browser on any device, sign in, and enter the code.
  plakd completes by itself once you approve; nothing is pasted back. The code
  expires after 15 minutes. Continue only if you started the login in plakd;
  if someone gave you a code, do not use it. The gateway does not run a
  CLI-local callback.
- **Grok** and **Claude** print the authorize URL and take the pasted code or
  callback URL; `c` then Enter re-copies.

`plakd logout <account>` revokes a usable credential at the provider and retires
it; a credential this build cannot use is retired locally, and the output says
the remote grant may remain active. `--local` never contacts the provider.
Claude OAuth has no pinned remote revoke, so its logout is always local.

Credentials live under `$XDG_STATE_HOME/plak/subscriptions/<provider>/`
(falling back to `~/.local/state`), mode `0700`, with the credential file at
`0600`. That is deliberately outside `~/.plak`, so wiping your plakd home does
not log you out.
On macOS, subscription storage rejects symlinked ancestors including `/tmp`
and `/var`; use a direct path such as one beneath `$HOME` for `XDG_STATE_HOME`.

## API keys

`plakd key set <account>` prompts for the key and writes
`~/.plak/secrets/<account>.key` at mode `0600`. `plakd key clear` removes it.
`plakd key status` reports presence without printing anything secret.

Gateway environment variables win over files — `OPENAI_API_KEY`, `XAI_API_KEY`,
`ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY` -- and plakd never loads a `.env` file.
While one of those is set, `plakd key set` and `plakd key clear` refuse to touch
the file store rather than pretending to work:

```
the gateway environment variable OPENROUTER_API_KEY overrides the stored key
```

Codex OAuth enrolls `gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6-astra`, `gpt-6.1-sol`, `gpt-6-sol`, `gpt-6-luna`,
`gpt-5.6-sol`, `gpt-5.6-terra`, and `gpt-5.6-luna`.
Other ChatGPT/Codex catalog rows, including retired
`gpt-5.3-codex-spark`, are not executable on this path.
Claude OAuth enrolls `claude-sonnet-5`, `claude-sonnet-5-5`,
`claude-haiku-5-5`, `claude-fable-5-1`, `claude-fable-5-2`, `claude-opus-5`,
and `claude-opus-5-5`. Fable requires explicit selection and may consume usage
credits instead of included subscription limits, depending on your plan.

Direct API models come from each provider's own model list, cached for six
hours under `~/.plak/cache/api-models/`. Offline, plakd uses the last cache,
else the table built into plakd. Anthropic reads `GET /v1/models` and admits
the Claude 5.x models and Opus/Sonnet 4.6 and later, including
`claude-haiku-5-5` and `claude-fable-5-2`; `claude-mythos-5-2` and Claude 4.5
models are listed as `needs review`. OpenAI
reads `GET /v1/models` (ids only) and admits `gpt-6.2-sol`, `gpt-6.2-astra`,
`gpt-6-luna`, `gpt-6-sol`,
`gpt-5.6-luna`, `gpt-5.6-sol`, and `gpt-5.6-terra`. Other text models are
`needs review`; speech, image, embedding, realtime, moderation and video
models are `not a coding model`. xAI reads `GET /v1/models` and admits
`grok-4.3`, `grok-4.5`, `grok-4.6`, and `grok-4.7`. Non-reasoning and
multi-agent variants, and `grok-build-0.1`, are `needs review`; image and
video models are `not a coding model`.

Effort is always explicit and must be on the model's published ladder
(OpenAI 6.2: `low`, `medium`, `high`, `xhigh`, `max`; older OpenAI profiles
also admit `none`; `none`
means "no reasoning", it is not what you get by leaving effort off;
Anthropic 5.x: `low` through `max`; Sonnet/Opus 4.6: `low`, `medium`, `high`,
`max`; `grok-4.7`, `grok-4.6` and `grok-4.5`: `low`, `medium`, `high`,
`xhigh`; `grok-4.3` also `none`). A model id the provider does not list
is refused before anything is sent, with the closest listed ids. Each response
may use the model's whole output limit (128k on the OpenAI and current Claude
rows). xAI publishes no output limit, and input and output share the model's
context (500k for `grok-4.7`/`grok-4.6`/`grok-4.5`, 1M for `grok-4.3`), so
plakd reserves 128k of that context for each response (never more than half
of it) and the rest is input. The input window is the provider's price
threshold where it has one (Haiku 5.5: 100k tokens; the OpenAI profiles: 272k
tokens; the xAI profiles: 200k tokens; longer prompts are billed at a higher
rate), else the full window (1M for the other Claude rows, 922k for those
OpenAI profiles, 372k for `grok-4.7`/`grok-4.6`/`grok-4.5`, 872k for
`grok-4.3`). A live xAI list that publishes a smaller context, threshold or
fewer efforts than plakd's reviewed table narrows the model to them. Windows are provider
tokens, not request bytes: after the first reply plakd compacts against the
input count the provider reports, so a 100k-token Haiku window holds about
100k tokens of conversation however many bytes that is. Set
`[api] full_window = true` to admit new API sessions under the full window
instead.

Because each response may use the whole output bound, the worst case for one
model round is that many output tokens at the provider's output price: 128k
output tokens on the OpenAI, current Claude and xAI rows. A turn with many
tool rounds can pay that per round.

A session keeps the window and the facts that change what it sends (effort
ladder, output limit) as it was created; if the provider later changes those,
reopening it says so. Explicitly fork/rebind through the host operations, or
start a new session.
An edit to a price threshold alone does not. For example:

```sh
plakd run --account openai --model gpt-5.6-luna --effort low -- hello
plakd agent --account anthropic --model claude-haiku-5-5 --effort medium
plakd run --account xai-api --model grok-4.7 --effort low -- hello
```

These commands spend API credits. `plakd models <account>` lists every model
the provider lists without making an inference request: its status (`usable`,
`needs review` or `not a coding model`, with the reason), efforts, working
and full window and output bound, and for a usable model its accepted
compositions and what `plakous-default` picks there: `native-ptc` (Codex Code
Mode) on the OpenAI API's `CodeModeOnly` models, `direct` on the Anthropic and
xAI APIs. `--composition js-ptc` and
`py-ptc` select the in-process evaluators. `py-sdk` selects the typed Python SDK on a
Direct-capable route, for a single-agent root with core tools only.
`plakd run`, `plakd agent` and a new hosted
session from your root template all make the same choice for the same model.
API sessions persist their exact credential binding. If you replace a key,
plakd refuses to resume the old binding under it; select the new target explicitly.

When a plakd build changes what an API route shows the model (its tools, base
instruction or default composition), sessions from the older build are not
re-presented under the new tools. The new build keeps its state in a new
directory; carry a session across with `plakd session export` and import, or
start a new one.

## Reading `plakd status`

Before a release or live run, use `plakd status --probe` to check the gateway's
account roster, or select accounts, for example
`plakd status --probe openrouter claude/work`. This contacts the providers
through the gateway without running inference. It can renew OAuth tokens that
are due. Non-OK rows include a reason and a remedy where applicable. Missing
credentials are informational unless explicitly selected; routes without a
pinned probe are also informational. Other failed checks exit nonzero.

For OpenAI, Anthropic and xAI API keys, a passing model-list check proves the
key authenticates, **not** that it can run inference. OpenRouter's key check
also refuses provisioning keys and exhausted key limits. A Claude
inference-only login may not permit the usage read; a usage-scope refusal
reports `not verifiable`, not `unauthorized`.

`plakd status` reads local state only; it makes no provider request and prints no
secrets. Up to two tables, `Ready` and `Setup needed`, with four columns. A
table with no rows is omitted.

**CREDENTIAL**, for an OAuth account: `Ready`, `Missing` (signed out),
`Refresh required`, `Unavailable`, `Revoked`, `Login required - plakd login <account>`
(an earlier-build login, or a payload this build cannot parse),
`Profile changed - run plakd login <account>` (a Grok or Claude login from an
older build or another profile),
`Written by a newer plakd build - use that build, or plakd login <account> to replace it`,
`Unsupported`.
When the local read itself fails, the cell is the state and the repair instead,
for example `Unsafe storage · …` with the path and chmod. A repair too long for the
column is `Unsafe storage - run plakd status <account> for the fix`; that
command prints the full path and chmod. The other rows still print, and
bare `plakd status` exits 0. For an API-key account: `Environment`, `Key file`,
`Missing`.

**PROFILE**, for an OAuth account: `Accepted`, `Action required`, `Inactive`,
`Unsupported`.

`plakd doctor` adds the credential's refresh history per account, e.g.
`ready · generation 13 · record 22h old · last refresh completed none 2xx 22h
ago`.

## Refresh and quarantine

Ordinary commands refresh their own tokens; `plakd refresh <account>` claims a
new grant immediately and prints when the new access token expires.

A refresh by one plakd process does not interrupt another: sessions and children
renew before their next model request while the account binding remains the
same. A different account refuses exact reopen. Restore the original account
or explicitly carry/rebind the conversation under the current configuration
and login through the host operations. Codex and Grok re-resolve an unavailable
or replaced receipt at the next prompt boundary; an unchanged binding permits
in-place reopen, while a changed login-selection fence requires explicit carry.
The host never reuses the old login's receipt or switches accounts implicitly.

If a running turn reaches an unavailable native credential before sending, it
waits rather than failing. The status line says `waiting for login` and names
the `plakd login <provider>` command to run in another shell. A same-account
login resumes the captured request once; interrupt/stop cancels the waiting turn.
Children already running can finish and their results stay queued while the
root waits. A different-account login ends the wait with a refusal, not a send
on that account.

Use **one login per machine; never copy credential dirs between hosts**.
Refresh tokens rotate: refreshing a copied directory can invalidate the source
machine's login. Harbor requires the host provenance marker written by a local
`plakd login <account>` and refuses copied or unmarked directories before refresh
or upload. Log in again on that machine; do not manufacture or copy the marker.
Pre-existing logins need one local `plakd login <account>` before Harbor trials.
If host identity is unavailable, normal login still succeeds with a warning;
the missing marker only prevents Harbor trials, not ordinary plakd use.

A Codex login made by an earlier plakd build must be redone once: run
`plakd login codex`, which replaces it locally. Until then `plakd status` shows
`Login required - plakd login codex` and Codex commands refuse it. This build cannot
remotely revoke such a login: to revoke it at the provider, run
`plakd logout codex` with the earlier build first.

The reverse also holds: a login a newer plakd build wrote is never used or
rewritten by an older build. Use the newer build; `plakd login <account>` in the
older build asks before replacing it (the newer build then logs in again).

When a refresh comes back with a result plakd cannot interpret unambiguously, the
credential is **quarantined** rather than used -- plakd fails closed instead of
guessing. `plakd status` names the quarantined credential and its login remedy.
`plakd status` and `plakd doctor` include sanitized OAuth error code and description,
time and generation for the last refresh failure when telemetry is available.

An ambiguous refresh is recorded **on disk**, so restarting the process does not
clear it. Codex and Claude then need `plakd login` again; SuperGrok retries under
a new credential generation on your next ordinary command, so its quarantine
usually clears itself. (plakd also keeps a separate, process-local publication
quarantine that does go away on restart; the durable one is what `plakd status`
reports as `Unavailable`.)

## Compositions

A composition decides how the model gets its tools: as ordinary tool calls,
or through programmatic tool calling (PTC), where the model writes a program
that calls the tools.

| Composition | Available on | Meaning |
| --- | --- | --- |
| `direct` | Direct-capable models/routes | Ordinary tool calls; refused for `CodeModeOnly` models |
| `plakous-default` | every account | The per-model recommended composition (the default) |
| `native-ptc` | where the vertical enrolls one: today **Codex and the OpenAI API** | The vertical's own PTC system; today only Codex Code Mode is enrolled |
| `js-ptc` | every account | plakd's JavaScript harness PTC |
| `py-ptc` | every account | plakd's Python harness PTC |
| `py-sdk` | every account | Typed Python SDK; single-agent root only, on a Direct-capable route |

The default follows the catalog: Codex `CodeModeOnly` rows take `native-ptc`,
and so does every OpenAI API model (plakd enrolls them as `CodeModeOnly`, as the
Codex catalog lists the same models); Grok, Claude, OpenRouter and the
Anthropic and xAI API accounts take `direct`. The OpenAI API shows the model the
Codex tools and the xAI API the Grok tools, without the subscription client's
identity. Override with `--composition` on
`plakd run` / `plakd agent`, or `composition = "..."` in a template.

Python cells use `exec_py {code, yield_time_ms?}` and may return while still
running (default and maximum initial wait: 10 seconds). Resume observation with
`wait_py {cell_id, yield_time_ms?, terminate?}`; waits default to 10 seconds
and clamp to 600 seconds. Termination resets a running interpreter without replay; a finished, unread
cell returns its result and keeps Python globals. Printed output beyond the
per-cell cap has an explicit truncation notice.
Steers yield observation without killing the cell, and nested agent/process
awaits are allowed.

Call tools using schema-named keywords or a dictionary. `asyncio` is
pre-imported, `help(tool)` prints its typed signature, and tool failures raise
`ToolError`. Structured results do not need `json.loads`; text stays text.

This build runs Python on micro-monty and JavaScript on djs, both in process
inside `plakd`. Exact reopen of a Code Mode, js-ptc, py-ptc or py-sdk session
recorded by an earlier out-of-process evaluator worker refuses before inference
with “recorded JavaScript evaluator engine contract changed; no inference was
dispatched” (or `Python`); such sessions are not migrated. Use the writing
build's `plakd session export <id>`, then this build's
`plakd session import <file>` (importable versions are 14 and 13). The carry
does not restore the former interpreter globals.

`js-ptc` and `py-ptc` are one plakd-owned harness class: custom, non-default, one
engine per agent. `exec_js` takes a JSON field `source` (an async module; emit
with `text(...)`); `exec_py` takes `code`. Neither is Codex-native Code Mode,
and an unsupported tuple fails before inference.

`native-ptc` and `js-ptc` run on the in-process djs evaluator; `py-ptc` and
`py-sdk` run on the in-process micro-monty evaluator. Both are part of every
`plakd` build, so there is nothing to install or locate. They bound memory,
fuel and recursion but do not isolate the host; use a container or VM for
that boundary.

Grok, Claude, OpenRouter and the Anthropic and xAI APIs have no native PTC
enrolled, so `--composition native-ptc` there (or on a Codex or OpenAI API
model that is not `CodeModeOnly`) is refused before inference, naming the
vertical and the alternatives: for example `Claude has no native programmatic
tool calling (native-ptc) enrolled; use js-ptc, py-ptc or direct`.

## Effort

The ladder is `none`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`.
`none` is an explicit API effort (no reasoning). Leaving `--effort` off is
still a missing effort, not `none`.

There is no default effort. Each catalog row decides: `--effort` is **required**
for a reasoning model and **refused** for everything else. `plakd models
<account>` is how you find out which is which before you run.

Which levels a given model accepts comes from that model's catalog row, not from
a fixed per-provider list. Codex and Claude OAuth offer `low` through `max`,
never `ultra`. Codex also refuses an explicit `ultra` bind; OpenRouter keeps
`ultra` where its model admits it.

OpenRouter is the exception to the requirement: its model ids are literal
dynamic selections, every model/wire tuple is custom and experimental, and it is
not a subscription catalog or a qualification claim. `plakd agent` on any other
account refuses to start without one:

```
plakd agent requires --effort or an effort in the [root] agent template
```

Put `effort = "low"` in the template `[root] agent` names and the flag stops
being mandatory for the sessions that use it.

OpenRouter sessions remain resumable when endpoints are added, removed or
reordered without changing the selected wire's admission guarantees. Changes
to those guarantees still refuse before inference; endpoint-list drift never
changes your route, account, protocol or credentials and never enables fallback.

## Protocol

`--protocol auto|chat|responses|messages` applies to OpenRouter only, default
`auto` → `chat`. OAuth accounts reject the flag at parse time. Chat is also the
recommended protocol for non-Anthropic models, since OpenRouter's Messages
translation can degrade multi-step tool use for some non-Anthropic models.
