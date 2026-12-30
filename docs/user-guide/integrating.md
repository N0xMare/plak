# Integrating a client

The repository ships one client, the [`plak` command line](cli.md). A
client talks to the Plak host over wire
protocol 14 on the authenticated `/wire` WebSocket, and reads a few JSON
routes beside it. The normative contracts are
[wire protocol 14](../spec/02-plak-product.md#44-wire-protocol-14) and
[ingress](../spec/02-plak-product.md#45-ingress). To build a Rust program on
the agent runtime itself instead, see [Embedding](embedding.md).

## Routes

| Route | Method | What |
| --- | --- | --- |
| `/wire` | `GET` with `Upgrade: websocket` | The wire protocol 14 socket. |
| `/api/settings` | `GET`, `HEAD`, `PUT` | The settings document and its revision; see [Configuration](configuration.md#reading-and-pushing). |
| `/api/gateway/status` | `GET`, `HEAD`, `POST` | Gateway readiness; `POST` also refreshes due subscription tokens. |
| `/api/gateway/accounts` | `GET`, `HEAD` | Gateway readiness without allowances; see [Gateway](gateway.md#gateway-status-on-the-host). |
| `/api/gateway/account/<account>` | `GET`, `HEAD`, `POST` | One account's row and allowance; `POST` also refreshes that account's token if due. |
| `/api/gateway/sign-in/{offer,start,complete,poll,cancel}` | `POST` | Signs in to a provider account; see [Gateway](gateway.md#signing-in-from-an-app). A refusal is `422` with its reason. |
| `/api/runners/status` | `GET`, `HEAD` | Relay presence and known roots of each paired runner. |
| `/api/machines` | `GET`, `HEAD` | What every paired machine is doing; see [Runners](runners.md#read-what-machines-are-doing). |
| `/api/machines/<name>` | `GET`, `HEAD` | One machine, with its threads, disks, networks, processes and last hour. |
| `/api/runners/<name>/dirs` | `POST` | Directories inside a paired runner's roots; see [Runners](runners.md#list-directories). |
| `/api/runners/<name>/clones` | `GET`, `HEAD` | Repository clones inside a paired runner's roots; see [Projects](runners.md#projects). |
| `/api/runners/<name>/folder` | `POST` | Branch, uncommitted files and distance from the remote of one folder. |
| `/api/runners/<name>/repositories` | `GET`, `HEAD` | GitHub repositories of the runner's `gh` login. |
| `/api/projects` | `GET`, `HEAD` | The stored projects. |
| `/api/projects/<id>` | `PUT`, `DELETE` | Saves or forgets a project under `If-Match`. |
| `/api/sessions/<session>/files/list` | `POST` | Lists a directory in the session's workspace. |
| `/api/sessions/<session>/files/read` | `POST` | Reads a file in the session's workspace. |
| `/api/sessions/<session>/files/search` | `POST` | Searches the session's workspace. |
| `/api/sessions/<session>/changes/status` | `POST` | The workspace's version-control status. |
| `/api/sessions/<session>/changes/diff` | `POST` | The workspace's diff. |
| `/api/sessions/<session>/processes` | `POST` | The session's running processes. |
| `/auth/login` | `POST` | Native `plak-host` only: exchanges a `user`-role bearer token (`{"token":"..."}`, `Content-Type: application/json`) for an `HttpOnly; SameSite=Strict` (`; Secure` on HTTPS) `plak_session` cookie (`200 {"ok":true,"exp":...}`). Returns `401` for an unknown token, `403` for an `owner` token or non-`same-origin` `Sec-Fetch-Site`, `415` for non-JSON, and `405 Allow: POST` for other methods. With a web build (`assets_dir`), a signed-out browser gets a built-in sign-in page for this call at `/`. |
| `/auth/logout` | `POST` | Native `plak-host` only: clears the `plak_session` cookie (`204`). |
| any other path | `GET`, `HEAD` | The web client build, if the deployment serves one. |

The six `/api/sessions/<session>/...` routes take a JSON body. The host finds
the session's machine and workspace itself; a body may add `"node"` to read a
child agent's view instead of the root's. A session reads only the machine it
was created on: `503` with `runner_unavailable` when that machine is offline
or was re-paired.

Every route requires an allowlisted principal: a name in the settings
document's `principals`. The host checks it again on every wire read, and
removing a principal closes its sockets.

Ingress refuses a request unless:

- it arrives on exactly the deployment's `WEB_ORIGIN` (HTTPS on Cloudflare or
  a TLS-terminated `plak-host`, `http://127.0.0.1:<port>` locally), with a
  matching `Host`;
- any `Origin` header equals `WEB_ORIGIN`, and a `PUT`, `POST` or `DELETE` carries one;
- a WebSocket upgrade is a `GET` to `/wire` with `Origin` equal to
  `WEB_ORIGIN` and no query string, and `/wire` is never fetched without an
  upgrade;
- the `/api/*` routes carry no query string.

Authentication depends on the host shell:

- **Native [`plak-host`](self-hosting.md):** named tokens hashed in
  `tokens.toml` with `user` or `owner` roles. Native desktop, mobile, and CLI
  clients send `Authorization: Bearer <token>` (and `Origin: <WEB_ORIGIN>` on
  writes and `/wire` upgrades). Browser clients call `POST /auth/login` from
  `WEB_ORIGIN` with a `user` token (`owner` tokens are refused with `403`) to
  obtain the `plak_session` cookie (`HttpOnly; SameSite=Strict`, plus `; Secure`
  on HTTPS); cookie-authenticated `/api/*` `GET`/`HEAD` requests accept either
  `Sec-Fetch-Site: same-origin` (browser same-origin fetches) or an exact
  `Origin: <WEB_ORIGIN>`. Revoking a token invalidates its cookies and closes
  every active `/wire` socket for that token's principal with `1008` (other
  valid devices for the same principal can reconnect).
- **Cloudflare Workers:** the principal is the email in the browser Access
  assertion (or `service:<client id>` for a scripted Access service token).
- **Local `workerd`:** the principal is the `--principal` name, authenticated
  by the `plak_local` cookie or `Authorization: Bearer <browser-token>`.

## Schema

`plak-wire-schema` prints the protocol 14 JSON Schema for both frame
directions:

```sh
cargo run -q -p plakd-wire-types --features schema --bin plak-wire-schema > wire-schema.json
```

It carries `binary_id: null`, so it is the same on every build of a source
revision. The [protocol 14 contract](../protocol/14/README.md) links the
schema pin and the client and host JSONL examples, and describes snapshot
assembly, live text, row repair and attachment status in detail. Rust
integrators can read the frame types in
[`plakd-wire-types::v14`](../../crates/hosting/plakd-wire-types/src/v14.rs) and the
shared intents and views in the same
[`plakd-wire-types`](../../crates/hosting/plakd-wire-types/src/lib.rs) package. It
is a repository-only package, not a supported SDK.

Versions match exactly. A Hello for any other protocol receives only
`version_mismatch` naming version 14. The operator console and terminal
requests are not part of protocol 14.

## Hello, find a session, attach

Each WebSocket message is one JSON frame. Send Hello first, within 10 seconds:

```json
{"frame":"hello","proto":14,"binary_id":"example-client","caps":[]}
```

The host answers `welcome` with its `proto`, binary ID, generation and
capabilities. Compare generations for inequality only. List sessions:

```json
{"frame":"request","id":1,"op":{"op":"list_sessions","include_archived":false}}
```

The answer with `id: 1` carries `rows`. Copy a row's `node` exactly as
returned and attach it:

```json
{"frame":"request","id":2,"op":{"op":"attach","node":{"tree_id":"<tree-id>","agent_id":"<root-agent-id>"}}}
```

The answer names an attachment, followed by `snapshot` parts. Assemble every
part of a page before applying it. Keep request IDs distinct, correlate
answers by `id`, and keep JSON integers such as `host_generation` exact (they
can exceed 2^53). Reconnecting means a new attach, never replaying a prompt or
inferring a lost outcome.

## Operations the host serves

| Operation | Notes |
| --- | --- |
| `ping` | Answers `pong`. |
| `list_sessions`, `watch_sessions`, `unwatch_sessions` | The session directory, once or as a stream. |
| `session_options` | What a new session can use: each paired runner's presence, the profiles and templates, and the gateway's accounts with whether each is ready. |
| `new_session` | Needs a UUID `request_id`, a `runner` (`{"name", "runner_id"}` of a paired runner), an absolute `workspace`, and either an optional `profile` or an inline root `template` with an optional `model` (`{"account", "model"}`, where the model must be the template's). `accounts` takes at most one `{"kind", "account"}` per provider kind and rebinds every template of that kind. Reuse the same `request_id` if the answer is lost. |
| `rename_session`, `archive_session`, `delete_session`, `stop_session`, `release_session` | Directory changes. Delete refuses a busy session. |
| `attach`, `detach`, `older_history`, `read_transcript_row`, `attachment_status` | Reading a session. |
| `intent` | Session intents on an attachment: prompt, follow-up and steer drafts (with uploaded image blobs), interrupt, compact, fork, queue edits, and the topology intents (open the navigator, mail, interrupt or close a node, stop all). |

`fork_session` with `compact: false` and a `client_id` copies an idle root's
history into a new session on the same runner, workspace and frozen profile.
It answers `moved` with the fork's node and ends the source attachment with
a `moved` frame naming the fork; a busy session answers `fork waits for an idle session`,
so retry with the same `client_id`. `compact: true` is unsupported; compact
the fork after attaching it.

A new session is refused unless the runner is paired under that exact machine
ID, the profile resolves to a root template, and the principal is allowed.
Creation is idempotent on `request_id`; a different request under the same ID
is refused.

## Limits

One frame is at most 16 MiB. A Home serves at most 64 sockets, and each
socket is rate limited; a socket that sends too fast is closed with
`message rate`. An uploaded image is at most 3,932,160 bytes in chunks of at
most 1 MiB, with at most 8 pending uploads per socket.
