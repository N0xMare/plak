# Plak and Plakous

Plak hosts software-engineering agents on one actor host: `Home`, `Tree` and
`Line` SQLite Durable Objects built from `plakd-core`'s hosted modules into
one WebAssembly bundle under [`deploy/cloudflare/host/`](deploy/cloudflare/host/).
The same bundle deploys to Cloudflare Workers or runs on your own machine
under `workerd`. Plakous is the embeddable Rust harness library underneath
it. The repository ships one client, the `plak` command line, and no
terminal or web UI: integrators build their own against the host wire
protocol.

Plakous owns the single-agent loop, tools, providers, admission, persistence
and recovery. The host adds product settings, hosted sessions, paired runners
and recursive orchestration above the public facade. Responses, Messages and
Chat Completions have separate protocol kernels so provider-specific behavior
does not disappear behind a lowest-common-denominator interface.

This is a rapidly changing pre-release prototype, not a hardened coding-agent
product. Agents execute commands and change files with the authority of the
runner they are placed on, without an OS sandbox or tool-approval gates. Use a
container or VM when you need an isolation boundary. See the
[security model](docs/user-guide/known-limits-and-security-model.md).

## Run a host

Supported platforms are Apple Silicon macOS and Linux x86_64. The standalone
`plak-gateway` and `plak-runner` binaries build for musl; the local host runs
under the pinned workerd, which needs macOS or glibc Linux. With Rust 1.100.0
and `just dev-tools install`, self-host locally with no Cloudflare account;
state persists in SQLite under `~/.local/state/plak-local`:

```sh
sh deploy/cloudflare/host/local/run.sh            # http://127.0.0.1:8788
```

Open the sign-in URL it prints; the token in it is in the state directory.

Model calls go through `plak-gateway`, the standalone credential gateway that
holds provider logins and API keys; `plak-runner` is the standalone runner
machine agents execute on. The [host README](deploy/cloudflare/host/README.md)
covers the local mode, gateway wiring and the Cloudflare deployment.

Subscription accounts are `codex`, `grok` and `claude`; API-key accounts
are `openai`, `xai-api`, `anthropic` and `openrouter`. Direct API accounts
have separate credentials and billing. Claude OAuth remains a first-class
route; use it at your own risk. See
[providers and accounts](docs/user-guide/providers-and-accounts.md) for login,
review notices, exact model selection and supported compositions.

## Drive the host from a shell

`plak` runs prompts, waits for answers, reads transcripts and reaches every
operation the host serves, with short output and stable exit codes for
scripts and agents. `plak mcp` serves the same sessions to an agent as
seven MCP tools on stdio. See [the command line](docs/user-guide/cli.md).

```sh
plak run "run the tests and summarize failures"
```

## Build your own client

The host serves wire protocol 14 on its authenticated `/wire` WebSocket, with
no version negotiation. Clients own rendering, navigation, input and local
preferences; settings, credential operations, admission and durable authority
remain on the host. Start with [Integrating](docs/user-guide/integrating.md)
for a handshake/attach transcript and client responsibilities. The
`plak-client` crate behind `plak` is repository-only and offers no supported
Rust API.

## Embed Plakous

A Rust application that owns construction, credentials, tools and persistence
can depend on the `plakous` facade instead of launching the product.
Default features are empty. Provider access, Code Mode, MCP and SQLite
are explicit feature choices; complete-workflow consumers need only the facade.

```sh
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
```

The [embedding guide](docs/user-guide/embedding.md) covers manifests, public
examples, in-process Code Mode evaluators and lifecycle. Cross-build session transfer uses
the versioned export document, not another build's native stores.

## Documentation and development

- [User guide](docs/user-guide/README.md): setup, configuration, the gateway and runner,
  client integration, orchestration and troubleshooting.
- [Behavioral specification](docs/spec/README.md): normative architecture,
  persistence, security and supported surfaces. Begin with the
  [overview and crate map](docs/spec/00-overview.md).
- [Reference configuration](docs/reference-config/) and
  [scenario homes](tests/fixtures/config-scenarios/): complete configuration examples.
- [Changelog](CHANGELOG.md), [contributing](.github/CONTRIBUTING.md) and
  [security policy](.github/SECURITY.md).

The host lives in [`deploy/cloudflare/host/`](deploy/cloudflare/host/) over
[`crates/hosting/plakd-core/`](crates/hosting/plakd-core/); the gateway and
runner binaries in [`bin/`](bin/); libraries in [`crates/`](crates/), with the
public facade in
[`crates/plakous/`](crates/plakous/). [`tests/`](tests/) contains offline
integration and consumer contracts. [`tools/`](tools/) supplies build, gate,
release and profiling entrypoints.

Use `just dev-tools install` for pinned development tools and
`just fast <packages>` for worker evidence, plus the groups your change
needs. Integration and publication gates are defined in
[spec 06](docs/spec/06-build-and-support-surface.md).
Live tests are opt-in and may incur provider usage; see
[testing and evidence](docs/spec/05-testing-and-evidence.md).

## License

Project-authored code is licensed under the [MIT License](LICENSE). The
published `plakous` facade package is licensed `MIT AND Apache-2.0` because
it includes Apache-2.0 excerpts. Third-party notices are in
[`crates/plakous/NOTICE`](crates/plakous/NOTICE) and the release inventory.

Third-party material keeps its upstream license:

- OpenAI Codex prompt and code-mode protocol material (Apache-2.0) carries
  its upstream license and attribution.
- The `plakous` facade links the in-process Code Mode evaluators: micro-monty
  for Python (`MIT AND PSF-2.0 AND Unicode-3.0`) and djs for JavaScript
  (`MIT OR Apache-2.0`). The release `THIRD-PARTY` inventory records their
  license expressions.
- Excerpts reproduced from the OpenAI Codex CLI (Apache-2.0, Copyright 2025
  OpenAI; license and notice in `crates/plakous/vendor/codex-prompt/`): the `apply_patch`
  grammar and description (`crates/plakous/src/packs/files/codex_patch.rs`,
  `crates/plakous/src/packs/files/text.rs`), the `exec_command` description
  (`crates/plakous/src/packs/process/text.rs`), and the model catalog facts in
  `crates/hosting/plakd-core/src/hosted/agent/fixtures/codex-reference-catalog.json`.
- Tool schemas adapted from xAI's [Grok Build](https://github.com/xai-org/grok-build)
  1.0.46 (Apache-2.0; license text in `crates/plakous/vendor/codex-prompt/LICENSE`):
  `crates/plakous/src/packs/process/grok.rs`.
- [pi](https://github.com/earendil-works/pi) material uses the MIT License
  (the same terms as [LICENSE](LICENSE)):
  - 1.10.0, Copyright (c) 2026 Earendil Inc.: the prompt in
    `crates/plakous/src/prompt_impl/bases/pi.rs` and the condensed descriptions
    in `crates/plakous/src/packs/files/mod.rs` and
    `crates/plakous/src/packs/process/text.rs`.
  - 1.1.0, Copyright (c) 2025 Mario Zechner: the file and shell tool schemas
    in `crates/plakous/src/packs/files/mod.rs` and
    `crates/plakous/src/packs/process/pi.rs`, and the preceding
    `CELL_PI_*_DESCRIPTION` texts retained in
    `crates/plakous/src/packs/files/mod.rs` and
    `crates/plakous/src/packs/process/text.rs`.
