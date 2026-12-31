# Credential gateway

`plak-gateway` is the only Plak process that opens the provider credential
store. It holds subscription logins and API keys and relays model calls to
the providers' pinned upstreams for its callers. A caller, such as a Plak
host, presents a caller key and never receives a credential. The gateway runs
no model, runner or agent tree. The contract is
[spec 02 §4.7](../spec/02-plak-product.md#47-the-credential-gateway).

## Files

| Path | What |
| --- | --- |
| `$PLAK_HOME/gateway.toml` | The service configuration; see [Configuration](configuration.md#gatewaytoml). `$PLAK_HOME` defaults to `~/.plak`. |
| `$PLAK_HOME/gateway/` | Caller records (`callers.json`), kill-switch flags (`flags.json`) and the `audit/` log. |
| `$PLAK_HOME/secrets/<account>.key` | API keys, mode `0600`. The `xai-api` account uses `xai.key`. |
| `$XDG_STATE_HOME/plak/subscriptions/` | Subscription logins (default `~/.local/state/plak/subscriptions/`). |
| `$XDG_RUNTIME_DIR/plak/gateway.sock` | The default Unix socket; without `XDG_RUNTIME_DIR` it is `$PLAK_HOME/gateway/gateway.sock`. |

Run every verb with the same `PLAK_HOME` and `XDG_STATE_HOME` as the service.

## Verbs

| Verb | What it does |
| --- | --- |
| `init [--tcp IP:PORT]` | Writes a fresh `gateway.toml` and creates the gateway directory. Refuses to replace an existing file. Never touches the store. `--tcp` must be a loopback or tailnet address assigned on this machine. |
| `serve` | Takes the exclusive holder lock on the store, then listens in the foreground until a signal or `drain`. |
| `status [--dry-run]` | The running service's instance, served protocol versions, address and flags, plus the count of audit lines that failed to append. `--dry-run` prints the `gateway.toml` path, `state_root` and socket without contacting the service. |
| `check [--json]` | Negotiates a version and lists the accounts. `--json` prints one object with the address, instance, versions and each account's credential status and generation. |
| `doctor` | The service's address and instance, or why it does not answer. |
| `caller add <id> --source <cidr> [--relay <accounts>] [--admin <accounts>] [--login <accounts>] [--key-out FILE]` | Issues a caller key. See below. |
| `caller list`, `caller rm <id>`, `caller rotate <id>` | Lists callers and their scopes, revokes one, or issues a replacement key. |
| `caller login <id> <accounts>...`, `caller login <id> --off` | Lets a caller sign in to these accounts too, or to none any more. See [Signing in from an app](#signing-in-from-an-app). |
| `disable [--account A \| --caller C] [--cut]` | Engages the kill switch. |
| `enable [--account A \| --caller C]` | Clears it. Local administrator only. |
| `drain` | Stops accepting work, waits for in-flight work, then exits. Local administrator only. |
| `audit [--since RFC3339] [--caller C]` | Prints audit metadata. Never prints secrets. |
| `accounts [account]` | Each held account's credential state, or one account's. |
| `login <account>` | Signs in to a subscription account. |
| `logout <account> [--local]` | Revokes a subscription login at the provider and retires it. `--local` retires it without contacting the provider. |
| `refresh <account>` | Refreshes a subscription credential now. |
| `key set\|clear <account>`, `key status [account]`, `key check [account]` | Stores a typed API key (echo off), deletes it, shows where each key comes from and its fingerprint, or [checks each credential with its provider](#checking-credentials). |
| `remove <account> [--yes]` | Removes a named, signed-out account after you type its name. |

The account verbs (`accounts` through `remove`) go to this home's own running
service over its Unix socket, as the local administrator. Start `serve` first.
`plak-gateway gateway <verb>` is accepted as the same verb.

The gateway installs no service definition. Run `plak-gateway serve` under your
own service manager, such as the [systemd
unit](one-linux-machine.md#3-start-the-gateway) for one Linux machine, with the
same environment you use for the other verbs. It needs no network listener of
its own beyond the ones in `gateway.toml`.

## Listeners

The service always listens on its Unix socket. A same-user peer on that
socket is the local administrator and presents no key. It may also listen on
one TCP address (`listen_tcp`). That address must be loopback or on the
tailnet (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`) unless `allow_non_tailnet`
is set, and a wildcard address is always refused. Every TCP caller presents a
caller key. The gateway has no TLS.

## Caller keys

`caller add` mints a key and stores only its hash. With `--key-out FILE` it
writes the key to a new private file and prints only that it did; otherwise it
prints the key once on standard output. `--source` is required and repeatable:
the caller is admitted only from those networks. Forwarded source headers
grant nothing.

Scopes name accounts as one exact account (`claude/work`), every account of a
kind (`claude/*`) or every account (`*`):

- `--relay <accounts>` (repeatable) lets the caller relay model calls and
  read facts, status and allowance for those accounts. Without `--relay` the
  key relays every account.
- `--admin <accounts>` (repeatable) also lets it log in, log out, refresh,
  set and clear keys and remove those accounts. A Plak host needs no admin
  scope.
- `--login <accounts>` (repeatable) lets it sign in to those accounts and
  nothing else. Without it the key signs in to none.

A remote login may sign in an empty account or the same provider
account again. A login as a different provider account is refused
(`local_admin_required`) before anything is stored; run it on the gateway
machine.

`rotate` replaces a caller's key and prints the new one. `rm` revokes the
caller. Both end the sign-ins that the caller has open.

### Signing in from an app

An app of a Plak host can sign in to `claude`, `codex` and `grok` once you
allow it, on the gateway machine:

```bash
plak-gateway caller list                         # find the host's id
plak-gateway caller login my-host claude codex   # or claude/work, 'claude/*', '*'
plak-gateway caller login my-host --off          # take it away again
```

The host keeps its key and what else it may do. It still cannot sign out,
refresh by force, set keys, or add or remove accounts, and a signed-in account
can only be renewed as the same provider account. Taking the permission away
ends the sign-ins that are open, and so do `caller rm`, `caller rotate` and
`disable`. One that the gateway is already finishing may still sign in. The host
cannot see how that ends, so it tells every device that the account may have
been signed in, also when the sign-in was ended. `audit` shows each sign-in with
its account, its caller and how it ended, never its link or code.

To start a sign-in accepts the account's compatibility notice, and that stays
when the sign-in is then given up or fails. A login that only waited for a new
notice can be used again from then on.

Everyone with a device token of that host can then sign in to those accounts
while they are empty, and an agent that can read such a token can too. Every
connected device gets a notice that names the account; if it was not you, run
`plak-gateway logout <account>`. A host that somebody else controls could show
you a sign-in of its own and keep the login, so allow it only for a host you
trust.

Before you go back to a gateway older than this permission (protocol 4), run
`caller login <id> --off` for each caller that `caller list` shows with
`login:`. An older gateway does not start with it. Revoked callers never have
it. An older `plak-gateway caller list` works with this gateway, but does not
show the permission.

## Kill switch and drain

`disable` stops new calls for every account, one account or one caller. With
`--cut` it also cancels matching relays in flight and discards their retained
output. A caller with admin scope can disable remotely; `enable` and `drain`
are local only. While a global disable is in force, the local administrator
can still run `enable`, `disable`, `drain`, `caller list` and `status`;
relays, facts and refreshes stay blocked for everyone until `enable`.

`drain` stops accepting and waits up to 30 seconds for in-flight relays and
refresh claims, then the process exits and releases the store. The
acknowledgement is not proof that the process exited: check your service
manager before starting the replacement. To upgrade, drain, wait for the old
process to exit, install the new release, then start `serve` again and run
`check`.

## Audit

`audit --since 2026-11-18T00:00:00Z` filters by an RFC 3339 time and
`--caller` by caller. For relays, `bytes_up` counts request body bytes the
gateway accepted, not bytes confirmed upstream. A hosted session's relays
carry `label`, such as `tree:<tree id>/agent:c1`: the session's tree and the
agent that made the model request. `plak diagnostics --json` maps each
session to its `tree_id`. The label is the caller's word, not checked by the
gateway. Retention is `audit_retention_days` (default 30).

## What the gateway relays

The gateway relays the subscription logins `codex`, `claude` and `grok`, the
API-key accounts `openai`, `anthropic`, `xai-api` and `openrouter`, and, when
`gateway.toml` names one, the [`openai-compat`](#a-local-or-lan-model-server)
server. Each goes only to its provider's pinned upstream. Each `[mcp.<server>]`
table relays the bearer stored as account `mcp-<server>` only by POST or the closing DELETE to that
table's exact URL, for a `line_tools` server marked `"gateway": true` (see
[Configuration](configuration.md#gatewaytoml)). Facts, status, allowance and refresh for those
accounts come from the same custody.

These environment variables in the gateway's environment override the stored
key files: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `XAI_API_KEY` and
`OPENROUTER_API_KEY`. While one is set, `key set` and
`key clear` for that account refuse with
`the gateway environment variable <NAME> overrides the stored key`. Named
accounts (`openai/work`) never read the environment. No `.env` file is read.
Changing the environment needs a gateway restart. If you upgraded from a build
that held a retired built-in `amp` token, revoke it and remove any leftover
`$PLAK_HOME/secrets/amp.key` file on disk manually (`plak-gateway key clear amp`
no longer recognizes `amp`).

## Checking credentials

`key check [account]` sends each account's pinned read-only request, a model
or usage listing and never a model call, through the running service and
prints one line per account: `ok`, or why the check failed. It never prints a
credential, and it exits non-zero when any check fails. Without an account it
checks every account that holds a key or login, except MCP accounts
and `openai-compat`, which have no such request. A subscription login is
refreshed first when its refresh is due.

## A local or LAN model server

The gateway can relay one OpenAI-compatible Chat Completions server, such as
`llama.cpp`, vLLM or Ollama, as the `openai-compat` account. Name it in
`gateway.toml` and restart the gateway:

```toml
[openai_compat]
base_url = "http://192.168.50.3:8080/v1"
```

The gateway relays that account only to `POST <base_url>/chat/completions`.
`base_url` is HTTPS, or plain HTTP to a numeric address that is loopback,
private (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), on the tailnet
(`100.64.0.0/10`) or IPv6 unique-local (`fc00::/7`). Plain HTTP to a host
name or a public address is refused; put TLS in front of such a server.

A server without authentication needs nothing more: `accounts` and `check`
show `openai-compat` as ready, and the gateway sends no `Authorization`
header. For a server that wants a key, run
`plak-gateway key set openai-compat`; the gateway then sends it as a bearer
token, and `key clear openai-compat` goes back to sending none. No
environment variable supplies this key.

A caller key must list `openai-compat` in `--relay` to use it. The home's
settings document names the same `base_url` in its
[`openai_compat`](configuration.md#openai_compat) table; a line refuses to
start while the two differ.

## Protocol versions and recovery

Hosted lines require gateway protocol v3 or v4; `GET /api/gateway/status` on
the host reports `incompatible` for a gateway without either. An ordinary model
round can resume delivery after a broken connection while the gateway still
holds the response, and a restarted line reattaches to the original response
from the beginning. Reattachment never resends the upstream request. Completed
responses stay in the gateway's memory for up to five minutes after they end,
within the original deadline and the limits of 32 MiB per transmission, 64 MiB
per caller and 256 MiB in total. A gateway restart loses that memory; a round
without evidence then settles as an abandoned model request and is never sent
again. Paid compaction and account operations do not resume.

## Private Workers VPC binding

A native [`plak-host`](self-hosting.md#gateway) does not use Workers VPC; it
reaches `plak-gateway` directly over loopback or private Tailnet HTTP with a
caller key.

A Cloudflare host reaches the gateway through a private Workers VPC service
binding (`GATEWAY`), not a public hostname. The gateway has one TCP listener,
so this binding takes it over.

1. Set `listen_tcp = "127.0.0.1:8181"` in `gateway.toml` (or choose another
   port), drain the running gateway, wait for it to exit, and start `serve`
   again.
2. Run a named private Cloudflare Tunnel connector on the gateway machine.
   Register a private HTTP service for it in the Connectivity Directory with
   origin `http://127.0.0.1:8181`, the same port. Never target a Unix socket
   or publish a gateway hostname. Put the service's ID in the deployment env
   file as `PLAK_HOST_GATEWAY_SERVICE_ID` for production.
3. Issue the host a key scoped to the connector's loopback source and only
   the accounts it needs, without admin scope:

   ```sh
   plak-gateway caller add hosted-gateway --source 127.0.0.1/32 --relay anthropic --key-out ~/host/gateway.key
   ```

   Repeat `--relay` for more accounts. Point `PLAK_HOST_GATEWAY_KEY_FILE` in the env file
   at that file and run `deploy.py secrets` (see the
   [host README](../../deploy/cloudflare/host/README.md#deploying)). The key,
   not the tunnel or the loopback address, authorizes the host.

`just gateway-vpc-offline` runs the binding adapter against a loopback test
gateway with synthetic traffic. It does not qualify a deployment; the host
README's owner-environment proof describes a disposable trial.

## Gateway status on the host

The host's `GET /api/gateway/status` (an allowlisted browser principal) and
`GET /admin/gateway/status` (the owner) report whether the gateway answers, its
latency and versions, and one row per account the host's key may relay:
`account`, `provider`, `credential`, `status`, `consent`, `ready`, `email`,
`plan` and sanitized `allowance` meters where supported. `POST` on either path
(the browser path requires a same-origin `Origin`) also refreshes subscription
tokens that are due, then reads their allowance again. Nothing else from the
gateway is passed on: no key, fingerprint or identity digest.

The status read waits for every account's allowance. A client that should
not wait for the slowest provider reads the list first and then each account
on its own:

- `GET /api/gateway/accounts` answers the same body without any `allowance`,
  from one gateway status read. It never contacts a provider.
- `GET /api/gateway/account/<account>` answers
  `{"account": <row>, "checked_at": <Unix ms>}` for one account, with its
  `allowance` where supported. `<account>` is the account as the list names
  it, such as `claude` or `claude/work`, with the slash unencoded. `POST`
  (same-origin `Origin` required) first refreshes that account's
  subscription token if it is due.

An account the gateway does not know, or one the host's key may not relay,
answers `404` with `{"error": "unknown_account", "checked_at"}`. A gateway
that cannot answer gives the same `503` body as the status read; a reachable
gateway that refuses the read answers `503` with
`{"gateway": "reachable", "error": "<code>", "checked_at"}`.
