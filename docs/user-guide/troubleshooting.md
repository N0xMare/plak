# Troubleshooting

This page lists the refusals the Plak host, `plak-gateway` and `plak-runner`
produce, grouped by where you see them.

## Installing

`install.sh` refuses any platform other than Apple Silicon macOS and Linux
x86_64 (`Intel macOS is not supported; build from source: ...`), a download
whose checksum does not match (`checksum mismatch for <tarball>`), and a
failed attestation check when `gh` is signed in. A release that ships `plakd`
instead of `plak-gateway` and `plak-runner` is refused with the URL of that
release's own `install.sh`; use that script for that release. A release
tarball without `plak` fails with `cannot extract the release executables`:
install that release with its own tagged `install.sh` too.

## The local host

| Message | Fix |
| --- | --- |
| `run.sh: workerd <version> is required; run just dev-tools install` | Run `just dev-tools install` and put `.dev-tools/bin` on `PATH`, or set `PLAK_WASM_WORKERD`. |
| `run.sh: state directory is in use` | One host serves a state directory at a time. Stop the other one, or use another `--state`. |
| `run.sh: --port must be a TCP port other than 80` | Choose another port. |
| `run.sh: --gateway takes a port and needs a readable --gateway-key-file` | Pass both flags, and check the key file's path and mode. |
| `unexpected files in bundle: <directory>`, `wrong bundle flavor`, `bundle identity mismatch` or `bundle refused: <error>` | Rebuild in a clean directory with `sh deploy/cloudflare/host/build.sh <dir>`, or drop `--bundle`. |

## HTTP answers from the host

| Status | Meaning |
| --- | --- |
| `401` | Unknown or invalid bearer token on native `plak-host` `POST /auth/login`. |
| `403` | The request failed authentication or the ingress checks: wrong origin or `Host`, a missing or foreign `Origin` on a write or upgrade, a non-`same-origin` `Sec-Fetch-Site`, a query string on an `/api` route, a principal that is not in `principals`, or an owner credential that does not match. On `plak-host`, browser requests need a `plak_session` cookie (from the sign-in page or `POST /auth/login` with a `user` token; `owner` tokens are refused with `403`) plus `Sec-Fetch-Site: same-origin` or exact `Origin`, or `Authorization: Bearer <user-token>`, and `/admin` needs an `owner` token or the `0600` Unix admin socket. Locally on `workerd`, a browser request needs the `plak_local` cookie or `Authorization: Bearer <browser-token>`, and `/admin` needs the owner token. |
| `415` | Non-`application/json` `Content-Type` on native `plak-host` `POST /auth/login`. |
| `503` | The deployment is incomplete (on Cloudflare: missing or equal Access audiences, missing `WEB_ORIGIN` or `ACCESS_ADMIN_CLIENT_ID`; locally: any Access variable set or a token missing), Access keys could not be fetched, or Home could not answer. |
| `405` | The method is not allowed on that path; the `Allow` header lists the ones that are. |
| `428` | A settings `PUT` without a strong `If-Match: "<revision>"`. |
| `412` | The `If-Match` revision is stale. `GET` the settings again and retry with its `ETag`. |
| `400` | The settings document does not parse or validate, or a browser push changed `principals` or `line_tools`. Only the owner's `PUT /admin/settings` changes them. |
| `501` | Runner pairing is not configured: local `workerd` never offers it, a Cloudflare deployment needs `RUNNER_LINK`, `HOME_ID` and `RUNNER_EDGE_KEY`, and native `plak-host` starts its in-process relay when `runner-relay.token` is present (`init` creates it; configuring `[runners.*]` without it fails startup). |

Invalid settings return `400` with the validation reason. An unreadable
request body returns a bare `400`.
Common causes: a `revision` other than `1`, an unknown key, both
`web_search_allowed_domains` and `web_search_blocked_domains` non-empty,
`web_search_max_uses` outside 1 to 20, `max_model_rounds` outside 1 to 1024, a
`compaction_trigger_percent` outside 1 to 100, `max_turns: 0`, an invalid
template name, or an empty or duplicate principal.

## Gateway status

`GET /api/gateway/status` answers `503` with one of these `gateway` values:

| Value | Fix |
| --- | --- |
| `unconfigured` | The host has no gateway binding or no `GATEWAY_KEY`. Locally, pass `--gateway` and `--gateway-key-file`; on Cloudflare, set `PLAK_HOST_GATEWAY_SERVICE_ID` and `PLAK_HOST_GATEWAY_KEY_FILE` (use the `PLAK_PREVIEW_` prefix for preview) and run `deploy.py secrets`. |
| `unreachable` | Nothing answered. Check that `plak-gateway serve` runs and listens on the TCP address the host uses. |
| `refused` | The gateway refused the host's key; `error` carries its code. Check the caller's `--source` networks and that the key was not rotated or removed (`plak-gateway caller list`). |
| `incompatible` | The gateway does not serve protocol v3. Upgrade it. |

A `200` with `accounts: null` and `accounts_error` means the gateway answered
but refused the status read. An account the host needs but does not list is
outside the caller key's `--relay` scope.

## The gateway

| Message | Fix |
| --- | --- |
| `gateway_unavailable: cannot reach unix:<socket>; ...` | The service is not running for this home. Start `plak-gateway serve` with the same `PLAK_HOME`, `XDG_STATE_HOME` and `XDG_RUNTIME_DIR` as the verb you ran. `plak-gateway` installs no service definition. |
| `gateway state_root <path> is not the host state home <path>; ...` | `state_root` in `gateway.toml` must equal the state home byte for byte. Remove it or fix the spelling. |
| `<path> already exists; edit it, it was not replaced` | `init` never replaces `gateway.toml`. Edit the file instead. |
| `a gateway tcp address cannot be a wildcard bind` | Use a specific loopback or tailnet address. |
| `<address> is not assigned on this machine` | `init --tcp` and `serve` need an address this machine has. |
| `the gateway environment variable <NAME> overrides the stored key` | Remove the variable from the gateway's environment and restart it, or keep using the variable. |
| `replacing an account or this verb needs the local administrator` | Run the verb on the gateway machine, as its user, over the Unix socket. |
| `compatibility confirmation was declined; nothing was sent to <account>` | Run `login` again and answer `y`. |
| `<account> is not a subscription account` | `login` is for `codex`, `claude` and `grok`; use `key set` for API accounts. |
| `the login attempt expired` | A device-code login was not approved in time. Run `login` again. |
| `callers.json: scope capability is unknown` | A caller has a permission that this older gateway does not know. Start the newer build, run `plak-gateway caller login <id> --off` for each caller that its `caller list` shows with `login:`, then start the older one. |
| `account removal was not confirmed; nothing changed` | Type the account name exactly, or pass `--yes`. |

### Subscription credential states

`plak-gateway accounts` and the host's gateway status show each login's state.

- `signed-out`, `revoked`, `login-required`: run `plak-gateway login <account>`.
- `refresh-required`: run `plak-gateway refresh <account>`, or `POST
  /api/gateway/status` from the host.
- `quarantined`: a refresh came back with a result the gateway could not
  interpret, so it refuses to guess. Log in again.
- `profile-changed`: `stored native login was written by an older build or
  another profile; replace the login`. Run `login`; it retires the old record
  locally (the old grant may remain active at the provider).
- `written-by-newer-build`: a newer build wrote the login. Use that build, or
  run `login` and answer `y` to `a newer build wrote this login. Replace it?`;
  the newer build must then log in again.

`native subscription storage is unsafe` means a path under
`$XDG_STATE_HOME/plak/subscriptions/` breaks the store's rules: directories
must be `0700`, files `0600` with one hard link, everything owned by you, and
no symlink on the way. On macOS, `/tmp` and `/var` are symlinks; set
`XDG_STATE_HOME` to a directory beneath `$HOME`.

## The runner

| Message | Fix |
| --- | --- |
| `runner edge configuration or consent is unavailable` | `runner.toml` has no valid `[edge]` or `[edges.<name>]` table, or `hosts` and the edge's `host_keys` do not both name the URL's home ID. Run `plak-runner allow <home ID> --edge-key <host public key> [--name <edge>]`. |
| `runner.toml cannot configure both [edge] and [edges]` | Remove singular `[edge]` or move it under `[edges.<name>]`; `runner.toml` accepts one form at a time. |
| `runner.toml: duplicate edge relay url across [edges]` / `duplicate edge host_key across [edges]` | Give every `[edges.<name>]` entry its own relay URL and distinct pinned host public key. |
| `invalid edge name: expected 1..=64 ASCII [a-z0-9][a-z0-9_-]*` | Use a short lowercase ASCII edge name starting with a letter or digit and containing no path separators or dots. |
| `runner edge URL does not identify this machine` | The URL's fingerprint is not the SHA-256 of this machine's identity. Recompute it as in [Runners](runners.md#1-choose-the-identities). |
| `runner edge consent must name a different home` | The URL's home ID is this runner home's own host ID. Use the hosted deployment's `HOME_ID`. |
| `runner machine identity is unavailable` | `/etc/machine-id` (Linux) or `IOPlatformUUID` (macOS) is missing or not a UUID. |
| `runner edge key: ...`, `runner edge token file: ...` | The key or token file is missing, invalid or unsafe. |
| `runner edge storage must be an owned private directory and single-link file` | Put the files in a `0700` directory you own, mode `0600` or `0400`, one link, no symlinks. |
| `configure [edge] in runner.toml before granting edge consent` | Add `[edge]` (or `[edges.<name>]`) first, then run `allow --edge-key [--name <edge>]`. |
| `invalid runner edge public key` | Pass the host public key exactly as `edge-key generate` or `edge-key public` printed it. |
| `host id "<id>" is not a lowercase uuid` | Use the lowercase, hyphenated home ID. |
| `runner.toml is invalid` | The file does not parse or has an unknown key. |
| `runner.toml: root <path> is not an absolute path` | Make every root absolute. |

A pairing that answers `422` carries the proof failure. Check that the uplink
runs (`plak-runner status` shows the edge URL), that the relay route has
`"hosted": true` and that the runner's consent pins the host's current key.
`409` means the pin changed during the proof or the machine is already paired
under another name; unpair that name first. On the relay, an HTTP `401` or
`403` means Access or relay admission refused, not that the runner revoked
consent.

## Creating a session

`new_session` answers a refusal without a reason when the request ID is not a
UUID, the runner is `local` or not paired under that exact machine ID, the
workspace is not absolute, the principal is not allowed, the settings are
missing, or the request ID was used for a different request. It answers
`malformed` with a message naming the problem when the profile is unknown or
has no root, the root template names another runner, a `profile` comes with an
inline `template` or `model`, the inline template is unknown, the `model` is
not the template's, or an `accounts` entry is of another kind or repeats one.

## A line refuses to start

A line that cannot be built settles `refused`, and the tree holds the node.
For a session's root, the prompt that was waiting ends with an error row
`prompt was not admitted: <reason>`, and the session is idle and can be
deleted. It takes no further prompt until you recover it, which builds the
line again. The reason names the cause:

| Reason | Fix |
| --- | --- |
| `a hosted line requires a paired runner` | Create the session on a paired runner. |
| `openai-compat without a configured openai_compat endpoint is unsupported on this hosted route` | Add the [`openai_compat`](configuration.md#openai_compat) table to the settings document. |
| `the gateway does not hold this home's openai_compat endpoint` | `gateway.toml` has no `[openai_compat]` table, or its `base_url` differs from the settings document's. Make them the same and restart the gateway. |
| `model is not a reviewed OpenAI Platform model` (or Anthropic API, xAI API), `model is not an enrolled Claude subscription model`, `model is not an enrolled Grok subscription model` | Use a model from [the hosted routes](providers-and-accounts.md#hosted-routes). |
| `this route requires a template effort the model publishes` | Set `effort` to one the model publishes. |
| `<feature> is unsupported on this hosted route` | The template asks for an optional tool its route does not serve (see [`tools`](configuration.md#templates)), a `web_search` option the route has no parameter for, or `requires_native_mint` on a child. |
| `unknown template` | The frozen profile names a template the settings revision lacks. |
| `the session cannot be reopened: its <input> changed since it was recorded`, or `... was created by an incompatible build` | The session froze its model and provider configuration when it was created, and they no longer match, for example because the provider changed the model's context window. Recover tries again and refuses again until they match. Fork the session to continue its history in a new one, or start a new session. |

A transient failure while building a line (settings read, gateway custody,
discovery) backs off for up to five minutes, or up to an hour when only a
sign-in helps, and does not refuse the line. The prompt waits meanwhile, and the
app and `plak run` say why:

| Reason | What to do |
| --- | --- |
| `<account> needs a sign-in` | Sign in from the app: what waits for the account then starts by itself. Or run `plak-gateway login <account>` on the gateway's machine and then send the prompt again as below, because the host does not hear of that login. |
| `this host's gateway key does not cover the session's account` | Give the host a key with `relay` for that account (`plak-gateway caller add`), or start a session on an account it covers. |
| `the gateway's kill switch stops the session's account` | `plak-gateway enable --account NAME`, or without `--account` when it stops them all, once whoever set it agrees. |
| `the session's account does not offer its model` | The provider's model list for the account lacks the session's model, as another plan can. Start a session with another model, or correct the one in the template. |
| `the gateway does not answer` | Start the gateway, and see [the gateway](#the-gateway). |
| `a newer version of the gateway wrote the account's login` | Start that version of the gateway again. To keep the older one, run `plak-gateway login <account>` on the gateway's machine and answer `y` to `Replace it?`; the newer version must then log in again. |
| `the gateway and this host are of different versions` | Install the same version of the gateway and the host. Each has its own compatibility notice of the provider, and a sign-in does not change that. |

To have the host try at once, press Try now in the app where it offers that. In
a terminal, take the prompt back with `plak interrupt SESSION` and send it again
with `plak send`: a new prompt never waits for the backoff. A sub-agent that
waits after `plak-gateway login` starts at its next try, within an hour.

Eight consecutive refused starts without a retry hint settle the line
`refused`. A seeded fork whose history does not match its recorded digest
settles `seed_refused`.

## During a turn

Model failures start with a headline naming the cause, followed by the raw
diagnostic:

- `the provider returned a rate-limit response` or `the provider reported
  that quota is exhausted`, with `retry after <n>s` when the provider said so.
- `the selected provider/model is temporarily unavailable`.
- `provider authentication failed`: the gateway's credential was refused. Check
  `plak-gateway accounts`.
- `the selected subscription requires interactive reauthentication`: run
  `plak-gateway login <account>`.
- `protected history cannot be replayed under the selected binding`: start a
  new session or switch back to the model and account that produced it.
- `the request exceeded the model or route context limit`: compact with the
  wire `compact` intent, or start a new session.
- `the provider refused this request under its usage policy`: this is not a
  credential failure. Rephrase, or start a fresh child with a handoff.

A model round that was sent but whose response was lost is never sent again.
If the gateway still holds the response, the line reattaches to it; otherwise
the round settles as an abandoned model request.

A runner `bash` call interrupted by a reset settles as an unknown outcome:
the command may have run. Check the workspace before asking for it again.

Each hosted line has its own logical storage budget. Deleting other sessions
cannot free space in it.

- `session store is full`: the line refused new work to preserve its reserve.
- `session store reserve is exhausted`: a running turn could not record its
  outcome. The line needs recovery before you continue. Do not repeat the prompt.
- `session store disk is full`: free physical space on the backing store.
  The logical reserve does not set aside disk blocks.

## Wire sockets

The host closes a socket with code `1008` and one of these reasons:

| Reason | Meaning |
| --- | --- |
| `access revoked` | The principal was removed from `principals`, or its identity expired. Reconnect after signing in again. |
| `message rate` | The client sent too many messages too fast. Back off before reconnecting. |
| `bad wire frame` | A frame did not decode, or the first frame was not a valid Hello. Check it against the schema. |

## Upgrading the host

**Home storage revision 6 and Tree storage revision 3 are a declared format
cut** to SQLite-only storage. A redeploy on the old state cannot fix it.

1. Before upgrading, use the old owner's access to save the JSON body of
   `GET /admin/settings` privately outside the state directory. If already
   refused, use your pre-cut export. A `null` body needs no restore.
2. Retire all sessions, including archived sessions. This reset discards
   history. Provision a fresh Cloudflare Home and object namespaces, or
   stop local `workerd`, move the whole state directory aside and restart
   with an empty directory. Do not reuse old Trees or local tokens.
3. With the new owner credentials, confirm `GET /admin/settings` returns
   ETag `"0"`. Send the saved document as `PUT /admin/settings` with
   `If-Match: "0"`. Expect `204`, then read it back. Re-establish runner
   pins separately. A `412` means someone already changed settings.

Home storage revision 8, Tree storage revision 4 and Line storage revision 10
are forward-only: once an object runs on a host that writes them, an older
host answers `retry_later` and refuses to open it. A Home at revision 6 or 7
and a Tree at revision 3 are migrated in place when they open; Home, Tree and
Line objects stored at an earlier revision are refused, not migrated. Roll
forward. Keep a settings export (`GET /admin/settings`) before deploying a
schema change.

Home revision 8 normalizes retired built-in Amp settings keys
(`root_external_agents`, `external_agent_default_mode`, template
`external_agents`, and `exposure.amp`) in place inside SQLite, while external
`PUT /admin/settings`, `host.toml`, `LINE_TOOLS`, and pre-revision-8 fleet
archives strictly reject them: remove those keys from deployment config
(`LINE_TOOLS` / `host.toml`) before deploying, and when restoring a
pre-revision-8 fleet archive, publish sanitized settings separately rather than
editing `settings.json` inside the archive (which breaks `manifest.json`'s
`settings_sha256` checksum) and run `plak import-all --skip-settings --adopt`. Live
lines whose frozen tool registry previously bound built-in `external_agent_*`
tools fail closed on reopen by design; start a new session, fork, or import
settled history to continue. On the gateway, revoke and remove any leftover
`$PLAK_HOME/secrets/amp.key` file manually (`plak-gateway key clear amp` no
longer recognizes the retired `amp` account).

A refused Home answers every request `503`. The Worker log names the stored
revision and the oldest this build reads in a line that starts with
`home admission failed:`. Read it with `wrangler tail` on Cloudflare, or in
the output of `run.sh` on a self-hosted host.

Opening an epoch-43 session store upgrades it to epoch 44 in place. A store
written at epoch 42 or older is refused in place and never migrated. Its
sessions do not cross either: the upgraded host restores only version 16
session exports (`plak import`), and builds that read the older store write
version 15.
