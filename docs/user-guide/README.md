# Plak user guide

Plak is a durable coding-agent system built on the Plakous library. It ships
four parts:

- **The Plak host**: run Home, Tree and Line natively with
  [`plak-host`](self-hosting.md) or use the [Durable Object bundle](../../deploy/cloudflare/host/README.md)
  on Cloudflare Workers or under the pinned `workerd`.
- **`plak-gateway`**: the credential gateway. It holds provider logins and API
  keys and relays model calls for the host, which never sees a credential.
- **`plak-runner`**: the runner machine. Hosted lines run their `bash` and
  file tools there, in a workspace you consent to.
- **`plak`**: the command line. It runs prompts, waits for answers and reads
  transcripts on a host, for you, your scripts or an agent; `plak mcp`
  serves the same sessions to another agent as MCP tools.

`plak` is the only client that ships here. A desktop app for Linux and macOS,
[the Plak app](app.md), is in a private repository for now.
Clients speak wire protocol 14 over the host's authenticated `/wire`
WebSocket.

Start here:

- **[Architecture](architecture.md)**: the crate map, the three trust zones,
  how a turn travels, Direct and Code Mode tools, and which customization to
  reach for first.
- **[Getting started](getting-started.md)**: install `plak`, the gateway,
  the runner and optionally `plak-host`, run `just doctor` and the isolated
  native sandbox (`just dev-host`), wire the gateway, push settings and
  connect the CLI.
- **[Plak on one Linux machine](one-linux-machine.md)**: from nothing to a
  first session, with a user and a systemd unit for the gateway, the host and
  the runner.
- **[Native self-hosting](self-hosting.md)**: run `plak-host` on Linux or
  macOS, authenticate devices, pair runners with zero restart, back up and
  restore snapshots, and upgrade safely.
- **[Nix flake, NixOS, and Home Manager](nix.md)**: install isolated packages,
  enter `nix develop`, and deploy `plak-host`, `plak-gateway` and `plak-runner`
  declaratively with zero secrets in `/nix/store`.
- **[Credential gateway](gateway.md)**: `plak-gateway` verbs, listeners,
  caller keys, the kill switch, `gateway.toml` and the private Workers VPC
  binding.
- **[Runners](runners.md)**: `plak-runner`, `runner.toml`, `identity`,
  `init-edge`, edge keys and pairing a runner with a native or Cloudflare host.
- **[Configuration](configuration.md)**: the hosted settings document, the
  deployment variables, `gateway.toml` and `runner.toml`.
- **[Providers and accounts](providers-and-accounts.md)**: the accounts the
  gateway holds and the routes hosted lines use.
- **[Agents and orchestration](agents-and-orchestration.md)**: templates,
  profiles, the working set and the topology tools.
- **[The command line](cli.md)**: `plak`, which runs prompts, waits for
  answers and reads transcripts from a shell, a script or an agent.
- **[The Plak app](app.md)**: the desktop app, how to install it and how to
  connect it to a host.
- **[Integrating](integrating.md)**: writing a client for wire protocol 14.
- **[Embedding](embedding.md)**: building a Rust application on the Plakous
  facade.
- **[Troubleshooting](troubleshooting.md)**: the refusals the host, gateway and
  runner produce, and what to do about them.
- **[Prompt renders](prompt-renders.md)**: where model-visible text lives and
  how its pins are checked.
- **[Limits and scaling](limits-and-scaling.md)**: tree, gateway, retry,
  command and runner channel bounds, and how agents start in a burst.
- **[Known limits and security model](known-limits-and-security-model.md)**:
  what the product does and does not protect.

The normative contracts are in [spec 02](../spec/02-plak-product.md):
[operator surfaces](../spec/02-plak-product.md#3-operator-surfaces),
[wire protocol 14](../spec/02-plak-product.md#44-wire-protocol-14),
[ingress](../spec/02-plak-product.md#45-ingress),
[host lifecycle and upgrades](../spec/02-plak-product.md#46-host-lifecycle-and-upgrades),
[the credential gateway](../spec/02-plak-product.md#47-the-credential-gateway)
and [the hosted host](../spec/02-plak-product.md#48-the-hosted-host).

> A runner's `bash` tool runs with the full authority of the user who runs
> `plak-runner`, with no approval gate and no OS sandbox. Run the runner as a
> dedicated user, in a container or in a VM if you need a boundary.
