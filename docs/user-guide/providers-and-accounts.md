# Providers and accounts

`plak-gateway` keeps provider credentials off the host. A line's template
names an account kind, and the host's caller key limits which accounts it
may use. Worker deployment secrets, including caller keys and optional MCP
bearers, stay out of Durable Object storage.

## Accounts

| Account | Kind | Connect with |
| --- | --- | --- |
| `codex` | ChatGPT / Codex subscription | `plak-gateway login codex` |
| `claude` | Claude subscription | `plak-gateway login claude` |
| `grok` | SuperGrok subscription | `plak-gateway login grok` |
| `openai` | OpenAI API | `plak-gateway key set openai` |
| `anthropic` | Anthropic API | `plak-gateway key set anthropic` |
| `xai-api` | xAI API; its key file is `xai.key` | `plak-gateway key set xai-api` |
| `openrouter` | OpenRouter API | `plak-gateway key set openrouter` |
| `openai-compat` | One OpenAI-compatible server the operator names, such as `llama.cpp`, vLLM or Ollama | `[openai_compat]` in `gateway.toml`; `plak-gateway key set openai-compat` only when the server wants a key |
| `amp` | Amp token for external-agent tools, not a model route | `plak-gateway key set amp` |

Subscription and API accounts have separate credentials and billing. The bare
spelling `xai` is refused: use `grok` for the subscription and `xai-api` for
the API.

Every model account except `openai-compat` accepts a local name, such as `claude/work` or
`openai/work`. A name is 1 to 32 characters: a lowercase letter, then
lowercase letters, digits or hyphens; `default` is reserved. A named account
selects only its own credential, with no fallback to the default and no
environment variable. Settings templates name an account kind (`claude`), and
the account the gateway relays for it is the default account of that kind,
unless the session chose another.

A new session may choose a named account per kind: the wire `new_session`
intent's `accounts`, a list of `{"kind", "account"}`, or
`plak run --account claude=claude/work` (and `plak new`, or `accounts` on the
`plak_run` MCP tool). The choice is frozen with the session. A choice the host
cannot honor is refused with `account_choice_invalid`, and a session that needs
one with `account_choice_required`; `plak accounts` lists the accounts.

`plak-gateway accounts` prints one row per account:
`<account>: credential=<state>` with, for API keys, `source=file`,
`source=environment (<VARIABLE>)` or `source=missing` and the key's
`sha256:` fingerprint. The states are `signed-out`, `ready`,
`refresh-required`, `refreshing`, `quarantined`, `login-required`,
`profile-changed`, `written-by-newer-build` and `revoked`.

## Subscription logins

`plak-gateway login <account>` first shows the account's compatibility profile
and notice revision and asks you to continue; declining sends nothing to the
provider. Then:

- **Codex** prints a verification URL and a one-time code. Open the URL on any
  device, sign in and enter the code. The gateway finishes on its own once you
  approve; nothing is pasted back.
- **Claude** and **Grok** print an authorize URL and read the provider's
  response, which you paste with echo off.

You can also sign in from an app of your host, with a link that you open in any
browser on any device. Allow it first with
[`caller login`](gateway.md#signing-in-from-an-app). A login that is
`quarantined`, `login-required`, `profile-changed` or `written-by-newer-build`
still needs `plak-gateway login`, and so does a change to another provider
account.

If a newer build wrote the stored login, `login` asks before replacing it; the
newer build must then log in again.

`plak-gateway logout <account>` revokes the login at the provider and retires
it. When this build cannot revoke the stored record it retires it locally and
says the remote grant may remain active. `--local` never contacts the
provider. `plak-gateway refresh <account>` claims a new grant now; the host's
`POST /api/gateway/status` refreshes only tokens that are due.

Logins live under `$XDG_STATE_HOME/plak/subscriptions/` (default
`~/.local/state/plak/subscriptions/`), directories `0700` and files `0600`,
outside `$PLAK_HOME`. Use one login per machine and never copy the directory
between machines: refresh tokens rotate, so refreshing a copy can invalidate
the original.

The Claude route uses the Claude Code client ID and sends Messages requests
that identify as Claude Code, including its client headers, system identity
text and billing attestation. Plak is not Claude Code or an official
Anthropic client. The `anthropic` API-key route does not use that identity.

A hosted line refuses a subscription account whose gateway facts do not show
current consent to the pinned notice. Every subscription catalog read, refresh
and model call takes a permit from the line's request gate, and each turn
gets its own allowance of model calls.

## API keys

`plak-gateway key set <account>` reads the key with echo off and stores it in
`$PLAK_HOME/secrets/<account>.key`, mode `0600`. `key clear` deletes it and
`key status` shows where each key comes from and its fingerprint, never the
key.

`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY` and
`AMP_PAT` in the gateway's environment override the default account's stored
key, even if the variable's value is invalid. While one is set, `key set` and
`key clear` for that account refuse:

```text
the gateway environment variable OPENROUTER_API_KEY overrides the stored key
```

Remove the variable from the gateway's environment and restart the gateway to
return to the stored key.

## Hosted routes

Every hosted line reaches its provider through gateway protocol v3. A
template's `composition` may be `direct`, `plakous-default`, `code-mode-js` or
`code-mode-py`; see [Templates](configuration.md#templates).

| Account | Route | Models a line admits | Effort |
| --- | --- | --- | --- |
| `openai` | OpenAI Platform Responses | `gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6-luna`, `gpt-6-sol`, `gpt-5.6-luna`, `gpt-5.6-sol`, `gpt-5.6-terra` | Required, one the model publishes |
| `anthropic` | Anthropic Messages | The usable rows of the reviewed bundled Anthropic table | Required, one the model publishes |
| `xai-api` | xAI Platform Responses | The usable rows of the reviewed bundled xAI table | Required, one the model publishes |
| `openrouter` | OpenRouter Chat | Models OpenRouter lists, under OpenRouter's default retention, so routing does not require zero-data-retention endpoints | Optional, one the model lists, never `none` |
| `openai-compat` | Chat Completions on the configured server | Any non-empty model literal; nothing is discovered or checked | Must be left out |
| `claude` | Claude subscription Messages | `claude-sonnet-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`, `claude-fable-5-1`, `claude-fable-5-2`, `claude-opus-5`, `claude-opus-5-5` | Admitted by the enrollment |
| `codex` | Codex subscription Responses | Models the Codex catalog, read through the gateway, admits | Admitted by the catalog |
| `grok` | SuperGrok subscription Responses | Models the Grok catalog, read through the gateway, admits | Admitted by the enrollment |

The effort ladder is `none`, `low`, `medium`, `high`, `xhigh`, `max`,
`ultra`. `none` is an explicit "no reasoning", not the same as leaving
`effort` out. A model outside its route's table refuses the line with, for
example, `model is not a reviewed OpenAI Platform model`.

The Anthropic and xAI routes bound input at the model's working window (below
its long-context price threshold) and output at the model's own limit. Each
model round can therefore spend up to that output limit, and a turn with many
tool rounds can pay it per round.

Only Codex templates may set `processing_tier` to `priority` or `ultrafast`.
The model catalog must offer the tier. Use `null` for Standard on Codex and
leave it `null` on every other route.

## Usage and allowance

The host's gateway status rows carry sanitized `allowance` meters for ready
subscription accounts and for OpenRouter. OpenRouter's meter comes from the
gateway reading `GET /api/v1/key`; the key is never returned. Other API-key
accounts report no allowance.
