# Known limits and security model

Plak is an agent harness, not a sandbox. This page summarizes what the hosted
product does and does not protect; the
[security specification](../spec/04-security-and-boundaries.md) is the
authority.

## The runner runs with its user's authority

A line's `bash` tool runs on the paired runner as the user who runs
`plak-runner`, with that user's full authority. A model-launched command can
read every file that user can read, write anywhere it can write, signal its
processes and use the network. There is no OS sandbox. The workspace roots in
`runner.toml` are consent, not containment: they limit which workspaces a
host may name, not what a command can reach.

If you need a boundary, run the runner as a dedicated user, in a container or
in a VM.

## No approval gates

Nothing pauses a model-requested tool call for your confirmation. Template
tiers narrow which tools are offered; they are not a security boundary,
because a shell can still do anything the runner's user can.

## Who can reach the host

On Cloudflare, every route and asset sits behind Cloudflare Access. Browser
routes admit only the principals the settings document lists; `/admin/*` admits
only the owner's service token, under a separate Access application. On native
[`plak-host`](self-hosting.md), authentication uses SHA-256 hashed named tokens
in `tokens.toml` (`0600`) with `user` and `owner` roles: browser logins exchange
a `user` token (never `owner`) for an HMAC-signed `HttpOnly; SameSite=Strict`
(`; Secure` on HTTPS) `plak_session` cookie, `/admin/*` admits `owner` tokens
over the TCP listener (HTTPS whenever `web_origin` is HTTPS) or local
peer-UID-verified requests on the `0600` Unix admin socket,
and `tailscale serve` is treated strictly as private HTTPS transport with no
proxy-header trust. The local `workerd` host admits plain HTTP on its loopback
origin only, with two random tokens in the state directory: anyone who can read
those files, or the browser cookie, acts as that principal or as the owner.

## Credentials stay in the gateway

The host never holds a provider credential. It holds one gateway caller key,
which can relay only the accounts its `--relay` scope names. Inside the
gateway, subscription logins live under `$XDG_STATE_HOME/plak/subscriptions/`
and API keys under `$PLAK_HOME/secrets/`, as plaintext files with mode `0600`
in `0700` directories. There is no OS keychain integration, so any process
running as the gateway's user can read them. Run the gateway as a user that
runs nothing else, and never on a runner machine. The gateway has no TLS: keep
its TCP listener on loopback or the tailnet, and use the private Workers VPC
binding for a Cloudflare host.

## Claude subscription OAuth

The `claude` route uses the Claude Code client ID and sends Messages requests
identifying as Claude Code, including its client headers, system identity
text and billing attestation. Plak is not Claude Code or an official
Anthropic client. The separate `anthropic` API-key route does not use this
identity.

## Forks stay on their parent's runner

A hosted child works in its parent's checkout, in its own fork of it
(`workspace: "fork"`), or in a directory on another paired runner (`machine`
with `workspace_path`). A fork cannot move between runners: a fork on another
machine is refused with `cross_runner_copy_unavailable`. A child that shares
its parent's checkout can change it at `mutate` when its template allows it,
and its shell commands can change it at any tier. See
[Agents and orchestration](agents-and-orchestration.md#workspaces-and-machines).

## Uncertain outcomes are not repeated

A model round that may have been sent is never sent again; without the
gateway's retained response it settles as abandoned. A runner call interrupted
by a reset settles as an unknown outcome: the command may have run. Neither is
retried for you.

## Compaction summaries depend on the model

When a session compacts, the model writes the summary that replaces the
earlier conversation. A model that recalls poorly across large tool outputs
can leave details out, and then re-reads files or redoes steps. When earlier
values matter in a long session, write them to a file the later steps read.

## Home storage upgrades are forward-only

Home storage revision 8, Tree storage revision 4 and Line storage revision 10
cannot be read by an older host. A Home at revision 6 or 7 and a Tree at
revision 3 are migrated in place (Home revision 8 strips retired built-in Amp
external-agent settings fields from persisted home settings); earlier Home,
Tree and Line revisions are refused. A deploy that upgrades storage cannot be
rolled back; keep a settings export before deploying.

Opening an epoch-43 session store upgrades it to epoch 44 in place. A store
written at epoch 42 or older is refused in place, not migrated, and its
sessions do not cross: a current host restores only version 16 session
exports, and builds that read the older store write version 15.
