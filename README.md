# Plak and Plakous

**Plak** runs coding agents in your own checkouts. Start a session from the
`plak` CLI, ask an agent to run tests or edit files, then reconnect to read
the transcript or queue more work. The hosted system can delegate tasks to
other agents and expose sessions to another client through `plak mcp`.

**Plakous** is the single-agent Rust harness behind Plak. It supports
multiple model providers and builds for native targets and WebAssembly.
Embed it in your own application, register tools and decide whether to
persist conversations. You don't need to deploy any Plak service.

Plak separates coordination, credentials and execution so a shell command
on a runner can't read the gateway's provider keys:

- The **Cloudflare Workers host** coordinates sessions. Its Durable Objects
  store session state, never provider credentials.
- **`plak-gateway`** holds API keys and subscription logins on a separate
  machine and relays requests for the accounts you authorize.
- **`plak-runner`** connects out from each workspace machine and runs file
  and shell tools there. The host needs no inbound access to your machine.

[Run Plak](#run-plak) · [Embed Plakous in Rust](#embed-plakous-in-rust) ·
[User guide](docs/user-guide/README.md)

> **Security and isolation.** Agents run commands and change files with the
> full authority of the user who runs `plak-runner`. There is no OS sandbox
> and no tool-approval gate, and runner workspace roots are consent, not
> containment. Run the runner as a dedicated user, in a container or in a VM
> when you need a boundary. Code Mode cells are bounded in memory, fuel and
> recursion but share their host process. See the
> [security model](docs/user-guide/known-limits-and-security-model.md).

## Run Plak

Use the same revision for the host, CLI, gateway, runners and guide: for this
checkout, [build all three executables from source](docs/user-guide/getting-started.md#build-from-source);
for a tagged release installed below, deploy the matching tag's host and follow
that tag's guide (for example, `v0.0.7` runners speak protocol 10 while this
checkout's host speaks protocol 11).

On Linux x86_64 or Apple Silicon macOS, the tagged [installer](install.sh)
puts all three executables in `~/.local/bin` without `sudo`. The host ships
as source. Use the same release for the host, CLI, gateway and runners.

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v0.0.8/install.sh | PLAK_VERSION=0.0.8 sh
export PATH="$HOME/.local/bin:$PATH"
```

**To run sessions**, use a Cloudflare host (preview). If you're setting one
up, [connect the gateway](docs/user-guide/gateway.md#private-workers-vpc-binding),
[deploy the host](deploy/cloudflare/host/README.md#deploying),
[push settings](docs/user-guide/configuration.md#reading-and-pushing) and
[pair a runner](docs/user-guide/runners.md#pair-a-runner-with-a-cloudflare-host).
For an existing host, start with [CLI access](docs/user-guide/cli.md#configure-a-host).

Save the Access client ID and secret on separate lines in a `0600` file.
Replace the URL, file path, paired machine name and workspace below with
your own. `plak run` sends a live model request and may incur charges.

```sh
plak host add team https://host.example.com --access-file ~/.config/plak/team.token --default
plak status
plak run --machine build --workspace /home/me/src/app "Run the tests and summarize failures"
plak log --last --full
```

**To try the host locally**, follow [Getting started](docs/user-guide/getting-started.md).
Local `workerd` lets you check gateway access, edit settings and connect a
client without a Cloudflare account. It cannot pair runners or start sessions.

## Embed Plakous in Rust

With Rust 1.100.0, run this example from the checkout root. It uses
`plakous::faux` to script deterministic answers without a provider account.
[The example](crates/plakous/examples/durable_session.rs) creates a SQLite
session, releases it and checks that reopening it preserves the conversation.

```sh
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
```

For a consumer next to this checkout, add the facade under `[dependencies]`.
Default features are empty. See the [complete example manifest](docs/user-guide/embedding.md#your-manifest).

```toml
plakous = { path = "../plak/crates/plakous", features = ["sessions-sqlite"] }
```

For a live model, [provider_direct.rs](crates/plakous/examples/provider_direct.rs)
shows how to bind an exact OpenRouter model and run one turn. The
[embedding guide](docs/user-guide/embedding.md#examples) covers the key-file
argument, feature selection and custom tools.

## Design principles and architecture

Plakous runs one agent at a time per line. Plak composes those lines into
a tree and keeps the session available when the client disconnects.

```text
                 plak CLI / plak mcp / your client
                               │  wire protocol 14 (authenticated /wire WebSocket)
                               ▼
  ┌────────────────────────────────────────────────────────┐
  │ Host: Cloudflare Workers or local workerd              │
  │   Home ─ settings, directory, sockets                  │
  │   Tree ─ one per session: agent tree, product rows     │
  │   Line ─ one per agent: runs Plakous turns             │
  │   holds no provider credential and runs no shell       │
  └───────────┬────────────────────────────────┬───────────┘
   model calls│ caller key        tool calls   │ pinned edge key,
              ▼                                ▼ relay sees ciphertext
  ┌───────────────────────────┐   ┌───────────────────────────────┐
  │ plak-gateway (self-hosted)│   │ plak-runner fleet (Mac, Linux)│
  │ provider logins, API keys,│   │ shell, files, git and jj      │
  │ MCP bearers               │   │ workspaces; dials out         │
  │ runs no shell or model    │   │ holds no model credential     │
  └───────────────────────────┘   └───────────────────────────────┘
```

- One owner drives each agent's loop, and every admitted root turn ends in
  exactly one terminal result.
- Each provider protocol (Responses, Messages, Chat Completions) has one
  codec. Authentication binds to the exact route with no fallback.
- Recovery never blindly repeats a model request or shell command. A lost
  model response can be recovered from the gateway; otherwise the request
  is abandoned. An interrupted runner command can have an unknown outcome.
- The coding core has six tools: `read`, `edit`, `write`, `bash`,
  `process_wait` and `process_stop`. By default the model discovers optional
  tools with `tool_search`. In Code Mode it calls tools from JavaScript or
  Python cells through `exec` and checks progress with `wait`.
- When the context window fills, Plakous can replace older tool outputs
  with placeholders before paying a model to summarize the conversation.
- Each Durable Object owns one kind of state and talks to the others only
  through receipted messages.

The [architecture guide](docs/user-guide/architecture.md) covers the crate
map, the turn lifecycle, tool presentation and where to customize.

### Compatibility

This checkout uses **wire protocol 14** for clients and **runner protocol 11**
for workspace machines. `plakous-runner` defines the portable protocol;
`plakd-runner` owns the native daemon, uplink and `git`/`jj` workspaces.
See [runner upgrades and shutdown](docs/user-guide/runners.md#versions-and-channels).

The runtime writes **epoch 44** and upgrades epoch 43 in place. Sessions
from before epoch 43 cannot cross the format cut, even by export and
import. Check the
[persisted versions](docs/spec/00-overview.md#persisted-versions) before
upgrading. Releases in the `0.0.x` series make no general compatibility promise.

## Documentation and development

- [User guide](docs/user-guide/README.md): setup, configuration, the gateway
  and runners, the CLI, client integration, orchestration and
  troubleshooting.
- [Architecture](docs/user-guide/architecture.md): how the crates, trust
  boundaries and turns fit together.
- [CLI and MCP](docs/user-guide/cli.md) and [client integration](docs/user-guide/integrating.md):
  run sessions from a script, another agent or your own client.
- [Behavioral specification](docs/spec/README.md): normative architecture,
  persistence, security and supported surfaces, starting from the
  [overview and crate map](docs/spec/00-overview.md).
- [Configuration](docs/user-guide/configuration.md) and
  [Push settings](docs/user-guide/getting-started.md#push-settings): the
  hosted settings document, with a complete example.
- [Changelog](CHANGELOG.md), [contributing](.github/CONTRIBUTING.md) and
  [security policy](.github/SECURITY.md).

The host lives in [`deploy/cloudflare/host/`](deploy/cloudflare/host/) over
[`crates/hosting/plakd-core/`](crates/hosting/plakd-core/); the `plak`,
`plak-gateway` and `plak-runner` binaries in [`bin/`](bin/); libraries in
[`crates/`](crates/), with the public facade in
[`crates/plakous/`](crates/plakous/). [`tests/`](tests/) holds offline
integration and consumer contracts, and [`tools/`](tools/) the build, gate,
release and profiling entrypoints.

Run `just dev-tools install` for the pinned development tools and
`just fast <packages>` for worker evidence, plus the groups your change
needs. [Spec 06](docs/spec/06-build-and-support-surface.md) defines the
integration and publication gates. Live tests are opt-in and may incur
provider usage; see [testing and evidence](docs/spec/05-testing-and-evidence.md).

## License

Project-authored code is licensed under the [MIT License](LICENSE), and so
is the published `plakous` facade package. Third-party notices are in
[`crates/plakous/NOTICE`](crates/plakous/NOTICE) and the release inventory.

Third-party material keeps its upstream license:

- The Code Mode `exec` pragma parser and `exec`/`wait` descriptions are
  adapted from OpenAI Codex (Apache-2.0); `crates/plakous/NOTICE` carries the
  upstream attribution and `crates/plakous/LICENSE-APACHE` its license.
- The `plakous` facade links the in-process Code Mode evaluators: micro-monty
  for Python (`MIT AND PSF-2.0 AND Unicode-3.0`) and djs for JavaScript
  (`MIT OR Apache-2.0`). The release `THIRD-PARTY` inventory records their
  license expressions.
- [pi](https://github.com/earendil-works/pi) material uses the MIT License
  (the same terms as [LICENSE](LICENSE)):
  - 1.10.0, Copyright (c) 2026 Earendil Inc.: the condensed tool descriptions
    in `crates/plakous/src/packs/files/text.rs` and
    `crates/plakous/src/packs/process/text.rs`.
  - 1.1.0, Copyright (c) 2025 Mario Zechner: the file and shell tool schemas
    in `crates/plakous/src/packs/files/` and
    `crates/plakous/src/packs/process/projection.rs`.
