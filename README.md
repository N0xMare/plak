# Plak and Plakous

**Plakous** is an embeddable single-agent harness library in pure Rust, with
no `unsafe` in project code, that also builds for WebAssembly. It follows
Pi's minimal-harness approach: a six-tool coding core (`read`, `edit`,
`write`, `bash`, `process_wait`, `process_stop`), in-process JavaScript
(`djs`) and Python (`micro-monty`) Code Mode, deferred capabilities found
through `tool_search`, Stage-1 observation masking before any paid
compaction, and one wire codec per provider protocol behind exact-route auth.

**Plak** is the durable coding-agent system built on Plakous. One actor host
(`Home`, `Tree` and `Line` Durable Objects) runs on Cloudflare or locally
under `workerd`; the self-hosted `plak-gateway` holds model credentials;
paired `plak-runner` machines run the shell; and the `plak` command line and
its `plak mcp` server drive sessions from a terminal, a script or another
agent.

> **Security and isolation.** Agents run commands and change files with the
> full authority of the user who runs `plak-runner`. There is no OS sandbox
> and no tool-approval gate, and runner workspace roots are consent, not
> containment. Run the runner as a dedicated user, in a container or in a VM
> when you need a boundary. Code Mode cells are bounded in memory, fuel and
> recursion but share their host process. See the
> [security model](docs/user-guide/known-limits-and-security-model.md).

Releases are `0.0.x`: they carry no API, wire or persisted-format
compatibility promise, and sessions cross builds through the versioned
session export document. The Cloudflare host is a preview.

## Design principles and architecture

Plak splits authority three ways, so no single machine holds both model
credentials and a shell:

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
  codec, every route is one registry row over it, and auth is bound to the
  exact route with no fallback.
- Uncertain effects are never repeated: a model round that may have been
  sent, or a runner command that may have run, settles as unknown instead of
  being retried.
- Optional tools stay out of the first prompt until the model searches for
  them, which keeps the prompt prefix cache-stable.
- Each Durable Object owns one kind of state and talks to the others only
  through receipted messages.

The [architecture guide](docs/user-guide/architecture.md) covers the crate
map, the turn lifecycle, tool presentation and where to customize.

## Quickstart: self-host locally

Supported platforms are Linux x86_64 and Apple Silicon macOS. Install `plak`,
`plak-gateway` and `plak-runner` from the release (static musl builds on
Linux; no `sudo`):

```sh
curl -fsSL https://raw.githubusercontent.com/N0xMare/plak/v0.0.7/install.sh | PLAK_VERSION=0.0.7 sh
```

Start the gateway, add an account and issue the host a caller key:

```sh
plak-gateway init --tcp 127.0.0.1:7878
plak-gateway serve                      # leave running; continue in another terminal
plak-gateway key set openai             # or: plak-gateway login codex | claude | grok
plak-gateway caller add local-host --source 127.0.0.1/32 --key-out ~/host-key
```

Run the host from a checkout. It needs Rust 1.100.0, `just`, and a Clang
that targets wasm32 (on macOS, an LLVM Clang named by
`CC_wasm32_unknown_unknown`). The first start builds the bundle; state
persists in SQLite under `~/.local/state/plak-local`:

```sh
git clone https://github.com/N0xMare/plak.git && cd plak
just dev-tools install && export PATH="$PWD/.dev-tools/bin:$PATH"
sh deploy/cloudflare/host/local/run.sh --gateway 7878 --gateway-key-file ~/host-key
```

Push a settings document as the owner, as shown in
[Getting started](docs/user-guide/getting-started.md#push-settings), then
connect the CLI:

```sh
plak host add local http://127.0.0.1:8788 \
    --bearer-file ~/.local/state/plak-local/browser-token --default
plak status
```

**The local host cannot pair runners yet**, so it cannot create sessions.
Use it to configure settings, check the gateway and develop clients; run
sessions on a [Cloudflare deployment](deploy/cloudflare/host/README.md#deploying)
with a [paired runner](docs/user-guide/runners.md).

## Quickstart: drive sessions with `plak` and `plak mcp`

With a host that has a paired runner, `plak` runs prompts, waits for answers
and reads transcripts, with short output and stable exit codes:

```sh
plak run --machine build --workspace /src/app "run the tests and summarize failures"
plak send --last --queue "then add a regression test"
plak log --last --full
```

`plak mcp` serves the same sessions to another agent as seven MCP tools on
stdio:

```sh
claude mcp add plak -- plak mcp
```

See [the command line](docs/user-guide/cli.md). To write your own client,
start with [Integrating](docs/user-guide/integrating.md); the host serves
wire protocol 14 with no version negotiation.

## Quickstart: embed Plakous in Rust

Depend on the facade. Default features are empty; providers, coding tools,
Code Mode, MCP and SQLite sessions are explicit choices. crates.io
publication is paused while the Code Mode engines are Git pins, so depend on
the release tag:

```toml
plakous = { git = "https://github.com/N0xMare/plak", tag = "v0.0.7", features = ["sessions-sqlite"] }
```

Build an agent over any configured model, create a durable session and run a
turn:

```rust
use std::sync::Arc;

use plakous::agent::AgentBuilder;
use plakous::construction::AgentBuilderSessionExt;
use plakous::model::ConfiguredLanguageModel;
use plakous::sessions::{AgentSessions, CreateSessionOutcome, SessionBackend, SessionOperationId};
use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};

async fn run(model: ConfiguredLanguageModel, root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let builder = AgentBuilder::new(
        model,
        ToolRegistryBuilder::default().freeze(),
        Arc::new(WorkspacePolicy::host(root, ".")?),
    );
    let sessions = AgentSessions::new(SessionBackend::sqlite(&root.join("sessions.sqlite3"))?)?;
    let CreateSessionOutcome::Created { session, .. } = builder
        .create_session(&sessions, SessionOperationId::new("create-1")?)
        .await?
    else {
        return Err("session was not created".into());
    };
    let result = session.agent().prompt("summarize the failing tests").await?.result().await?;
    println!("{}", result.text().unwrap_or_default());
    let locator = session.release().await?; // persist locator.to_string() to reopen later
    println!("reopen with {locator}");
    Ok(())
}
```

Run the complete version offline from a checkout:

```sh
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
```

The [embedding guide](docs/user-guide/embedding.md) covers features,
providers, Code Mode, durability and the other examples.

## Documentation and development

- [User guide](docs/user-guide/README.md): setup, configuration, the gateway
  and runners, the CLI, client integration, orchestration and
  troubleshooting.
- [Architecture](docs/user-guide/architecture.md): how the crates, trust
  boundaries and turns fit together.
- [Behavioral specification](docs/spec/README.md): normative architecture,
  persistence, security and supported surfaces, starting from the
  [overview and crate map](docs/spec/00-overview.md).
- [Configuration](docs/user-guide/configuration.md) and
  [Push settings](docs/user-guide/getting-started.md#push-settings): the
  hosted settings document, with a complete example.
- [Reference configuration](docs/reference-config/) and
  [scenario homes](tests/fixtures/config-scenarios/): library and legacy TOML
  references, not hosted settings.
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

- The OpenAI Codex Code Mode protocol snapshot (Apache-2.0) in
  `crates/plakous/vendor/codex-code-mode-protocol/` carries its upstream
  license and attribution.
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
