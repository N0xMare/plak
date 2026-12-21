# Embedding Plakous in your own Rust program

Plakous runs one agent inside your Rust program. You can try the
[offline examples](#examples) without a provider key, gateway, runner or
host. For a complete workflow, depend on the `plakous` facade alone.
crates.io publication is paused while the
`codemode` engines, djs and micro-monty, are Git pins, so depend on
`plakous` by Git at a release tag or on a source checkout by path.
Use Rust **1.100.0** or later and edition **2024**. Supported platforms are Linux
x86_64 musl and Apple Silicon macOS. For how the library fits under the
product, see [Architecture](architecture.md).

## Three explicit choices

Choose your model, tool presentation and session backend explicitly. They are
separate inputs, not arbitrary independent combinations: admission refuses
unsupported combinations without switching routes.

- A Custom `LanguageModel` exposes its tools directly. Every agent tool call
  is a Direct call.
- A Custom descriptor cannot gain native enrollment by copying a provider's
  protocol or model names.
- SQLite sessions can be released and reopened; mutating tools require a
  required-durability backend, not merely the `sessions-sqlite` feature.

## Features

Defaults are empty. Agent, construction, model, tools, profiles, prompts and
`faux` are always available, as is `application` on native targets.
Session workflows (including the feed)
need `store`, which includes the SQLite engine on native targets.

| Feature | Adds |
| --- | --- |
| `coding-tools` | The six-tool coding core in `plakous::tools`: the files pack (`read`, `edit`, `write`), the process pack (`bash`, `process_wait`, `process_stop`) and the standard coding menus |
| `codemode` | `plakous::codemode`: the in-process djs (JavaScript/TypeScript) and micro-monty (Python) engines with bounded memory, fuel and recursion and durable suspend/resume; pure Rust, also builds for `wasm32-unknown-unknown` |
| `image-decode` | `plakous::tools::ToolImageDecoder`: bounded PNG, JPEG, GIF and WebP decoding and downscaling for tool-result images |
| `store` | `plakous::sessions` with `SessionBackend::memory` (`:memory:` SQLite) and `SessionBackend::sqlite` |
| `sessions-sqlite` | Alias of `store` |
| `sessions-wasm-sql` | wasm32 only: `SessionBackend::open_wasm_sql` over a Durable Object's SQL storage; implies `store` |
| `anthropic`, `openrouter` | Provider integrations and explicit credential/model inputs |
| `openai`, `xai` | Provider integration exports; the native `OpenAiLanguageModel`/`XaiLanguageModel` additionally require `codex`/`grok`, respectively |
| `auth` | Credential store, OAuth, pins and account binding; API exports remain explicit |
| `codex`, `grok`, `claude` | Independent native subscription admission/authentication; API re-export selection remains explicit |
| `openai-compat` | Direct Chat Completions to an operator-configured OpenAI-compatible endpoint |
| `mcp` | MCP client integration |
| `web-fetch` | Local page fetching |
| `external-agents` | `plakous::external_agents`: the Amp Threads client and the `external_agent_*` tool pack |
| `wasm-runtime` | wasm32 only: `plakous::runtime::WasmRuntime` over the JavaScript host's timers and clocks |
| `full` | All supported native features above, plus internal integrations outside the supported API |

On native targets, `application::run_once_until_signal` takes your cancellation
future. It does not install Ctrl-C handling, open browsers or read terminal
secrets; those are product adapters.

## Your manifest

For the offline `plakous::faux` examples in this checkout, put your consumer
crate alongside the `plak` directory and use this manifest:

```toml
[package]
name = "my-agent"
version = "0.1.0"
edition = "2024"
rust-version = "1.100.0"

[dependencies]
plakous = { path = "../plak/crates/plakous", features = ["sessions-sqlite"] }
tokio = { version = "1.48", features = ["rt-multi-thread", "macros", "sync", "time"] }
serde_json = "1.0"
tempfile = "3.23"
```

If you pin a Git tag, use that tag's examples and dependencies. For example,
[v0.0.7](https://github.com/N0xMare/plak/tree/v0.0.7/crates/plakous/examples)
has no `plakous::faux`. Its offline examples use `common/scripted.rs` and
also need `uuid = { version = "1", features = ["v4"] }` and `futures-util = "0.3"`.

Select `openrouter` as well for `provider_direct`. These utility dependencies
belong to the examples, not the facade's API. Keep a downstream `Cargo.lock`,
fetch its closure, then use `--locked --offline` for reproducible offline runs.

No facade feature selection needs a `[patch]` table, including `codemode`. The
engines are linked into your program in process; there is no evaluator
executable to build, ship or locate.

## Examples

Start with these deterministic examples from the checkout root. They use
`plakous::faux` to script model responses. The last one checks that a
[released session reopens with identical history](../../crates/plakous/examples/durable_session.rs).

```sh
cargo run --locked -p plakous --example cancellation_shutdown
cargo run --locked -p plakous --example direct_custom_tool --features sessions-sqlite
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
```

[provider_direct.rs](../../crates/plakous/examples/provider_direct.rs) uses
OpenRouter. Run it without arguments to print usage without contacting the
provider. **The second command makes live requests and may incur charges.**
Pass the path to a private key file outside the checkout, never the key
itself, and the exact model ID:

```sh
cargo run --locked -p plakous --example provider_direct --features openrouter
cargo run --locked -p plakous --example provider_direct --features openrouter \
  -- "$HOME/.config/openrouter-key" openai/gpt-4o-mini
```

Do not use `with_plak_attribution` in your own app: those headers identify
Plak product traffic.

To try a local MCP server, supply a tool name, executable and any server arguments:

```sh
cargo run --locked -p plakous --example mcp_tools --features mcp \
  -- TOOL /path/to/mcp-server [server-args...]
```

`mcp_tools` starts an explicit stdio server, freezes one named tool and
registers its pack without calling the tool or a model. Use the frozen
registry's definitions when configuring the model, as in `direct_custom_tool`.
For a portable runtime, see the Cloudflare host in
[`deploy/cloudflare/host`](../../deploy/cloudflare/host/README.md).

## Pick a presentation

Expose your tools directly. Put your frozen registry's selected definitions
into `ProviderBehaviorConfiguration.tools` as local `ConfiguredTool` entries;
registering an executor alone does not expose it. `direct_custom_tool` shows this, together with streamed
turn events and a reopen from a persisted locator string.

With `coding-tools`, `tools::standard_coding_packs` gives the same six-tool coding
core the Plak host presents: `read`, `edit`, `write`, `bash`,
`process_wait` and `process_stop`. With `codemode`,
`codemode::code_mode_registrations` wraps your nested tools in two tools,
`exec` and `wait`, that you present directly; the model then writes cells
that call the nested tools.

The agent has no separate programmatic-composition mode.

## Run code cells yourself

Hosts that drive cells themselves can use `plakous::codemode` directly (the
`codemode` feature). A cell runs JavaScript or TypeScript on djs, or Python on
micro-monty, in your process. The engines bound memory, fuel and recursion and
capture stdout and stderr, but they give no OS isolation from your process:
use a container or VM for that boundary. A cell waiting on
`call_tool(name, args)` can be suspended to bytes as a `SuspendedCell`,
dropped, and later restored and resumed with the tool results, for example in
a Durable Object across hibernation. Python suspends on a single synchronous
call and on `await`/`asyncio.gather` batches. Your host answers each tool call;
the cell never receives credentials, stores or executors.

## Construction

Once your provider returns a sealed `ConfiguredLanguageModel`, pass it to
`AgentBuilder::new(configured, registry, workspace)`. Call `build()` for an
agent without a session store. With `store`, import
`plakous::construction::AgentBuilderSessionExt` and call
`builder.create_session(&sessions, operation_id).await` to create and attach
the agent in an existing `AgentSessions` store. Use explicit session requests
for seeded histories and reopening by locator.

With `openai`, use `OpenAiPlatformModelBuilder` to bind an exact reviewed
model and caller-supplied API-key source. Set the caller's input budget with
`context_envelope`, seal the builder, select behavior on the
sealed authority and pass both to `OpenAiPlatformModel::new` on native builds.
On wasm, use gateway custody: await `OpenAiPlatformModel::with_gateway`
with the authority, selection, relayed transport and clock.
Call `configured().await` on the resulting
shared model before building the agent. If you need a native implementation of
the portable HTTP port, construct
`plakous::runtime::http::NativeHttpTransport::new(deadline)`; you do not need
an internal transport dependency.
Use `plakous::runtime::http::RouteTransport::direct()` when a native provider
method asks for a route transport, for example when listing OpenAI models.

For Codex subscriptions, use the authenticated `NativeSubscriptions`
workflow. Its `ResolvedProvider::configured_model()` is the builder input.
Use `retrieval_port()` and `image_gen_port()` for its bound side requests.

`plakous::construction` computes facts the library already owns:
`CustomProviderConfigurationRequest` derives descriptor selection fields;
`bind_custom_model_authority` binds authority after the context contract is
sealed; and `provider_model_projection_identity` derives a projection target.
You still supply your own issuer identities, policy
and evidence. Conflicting inputs are refused, not repaired.

## Durability and lifecycle

Mutating tools need `LocalDurabilityDisposition::DurableRequired` **and** a
session store. Select `store` (alias `sessions-sqlite`) and construct a file
backend through `AgentSessions`.
Store and workspace paths must not pass through a symlink; the store refuses
them as storage unavailable. On macOS, `/tmp` and `/var` (and so the default
temporary directory) are symlinks: canonicalize such a path first, as the
examples do with `std::fs::canonicalize`.
This runtime writes **epoch 44** and upgrades epoch 43 in place. It refuses
earlier stores, and hosted exports from before epoch 43 cannot restore those
sessions. A `SessionLocator` identifies a session in its store, not a portable
copy. See [persisted versions](../spec/00-overview.md#persisted-versions).

Within the same format/build, persist a locator with `to_string()` after
release and recover it with `parse::<SessionLocator>()` on restart. Keep the
backend and immutable runtime binding consistent. `SessionOperationId` is an
idempotency key: reuse it for an identical logical operation's retry, never for
different inputs.
Compaction operation IDs must not end in `:placeholders`: that suffix is
reserved for the runtime's unpaid continuation of a failed fold. External
compaction submissions with it return a typed invalid-input refusal before
writing the ledger.

If your policy paused a tool for approval and the workspace root's device or
inode changed, normal reopen refuses to restore the decision even at the
same path. To abandon the turn without running the tool, use a new
operation ID and `OpenSessionRequest::closing_effect_decision_barriers`
with `AbandonmentCause::ProcessLost` after owner loss or `Interrupted` after
a planned handoff.

Take a turn's `TurnEvents` to stream observations; the final `TurnResult`, not
an event, is terminal authority. Observation loss must not replace the result.
`TurnResult::text()` returns the final response's concatenated text, if any.
It excludes refusal blocks and text from earlier tool-calling steps.
If you need to distinguish a textless success from an error or cancellation,
inspect `outcome()` or `error()`.
Cancellation settles one turn and leaves the agent usable. Shutdown is
terminal: it cancels and joins owned work and refuses later prompts. See
`cancellation_shutdown` for both paths, `durable_session` for exact reopening
and `direct_custom_tool` for events and a persisted locator.

## References

- [Build and support](../spec/06-build-and-support-surface.md): features, patch tables and public contracts.
- [Library semantics](../spec/01-plakous-library.md): admission, engines, sessions and lifetime.
