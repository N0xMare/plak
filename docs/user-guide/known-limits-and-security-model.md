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
only the owner's service token, under a separate Access application. The
local host admits plain HTTP on its loopback origin only, with two random
tokens in the state directory: anyone who can read those files, or the
browser cookie, acts as that principal or as the owner.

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

## Hosted trees share one workspace

Hosted trees cannot mint isolated copies: a child cannot fork a workspace or
move to another runner, so every child works in its parent's workspace, at
`mutate` when its template allows it. Its shell commands can change that
workspace at any tier.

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

Home storage revision 5 and Line storage revision 8 cannot be read by an
older Worker. A deploy that
upgrades it cannot be rolled back; keep a settings export before deploying.
