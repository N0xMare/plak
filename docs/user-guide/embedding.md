# Embedding Plakous in your own Rust program

Plakous is an embeddable single-agent library. plakd is the host and operator CLI built
on it. Depend on `plakous` from crates.io, or on a source checkout by path.
Use Rust **1.100.0** or later and edition **2024**. Supported platforms are Linux
x86_64 musl and Apple Silicon macOS.

## Four explicit choices

Choose your model, tool presentation, evaluator and session backend explicitly.
They are separate inputs, not arbitrary independent combinations: admission
refuses unsupported combinations without switching routes or interpreters.

- A Custom `LanguageModel` can expose tools directly without an evaluator.
- Native Codex Code Mode requires an enrolled Codex/OpenAI target. A Custom
  descriptor cannot gain enrollment by copying Codex protocol or model names.
- A Custom model can use `ProductJavaScriptV1` with the neutral
  `CodingPresentation::Pi` vocabulary and its own extension evidence. This is
  consumer-owned composition, not a provider-native claim.
- SQLite sessions can be released and reopened; mutating tools require a
  required-durability backend, not merely the `sessions-sqlite` feature.

## Features

Defaults are empty. Agent, application, construction, model, tools, profiles
and prompts are always available. Session workflows (including the feed)
need `store`, which includes the SQLite engine on native targets.

| Feature | Adds |
| --- | --- |
| `codemode` | `plakous::codemode`: the in-process djs (JavaScript/TypeScript) and micro-monty (Python) engines with bounded memory, fuel and recursion and durable suspend/resume; pure Rust, also builds for `wasm32-unknown-unknown` |
| `composition` | Code Mode and JavaScript PTC on the in-process engines; implies `codemode`; no credentials or HTTP |
| `composition-python` | Python PTC and the typed Python SDK; implies `composition` |
| `store` | `plakous::sessions` with `SessionBackend::memory` (`:memory:` SQLite) and `SessionBackend::sqlite` |
| `sessions-sqlite` | Alias of `store` |
| `sessions-wasm-sql` | wasm32 only: `SessionBackend::open_wasm_sql` over a Durable Object's SQL storage; implies `store` |
| `anthropic`, `openrouter` | Provider integrations and explicit credential/model inputs |
| `openai`, `xai` | Provider integration exports; the native `OpenAiLanguageModel`/`XaiLanguageModel` additionally require `codex`/`grok`, respectively |
| `auth` | Credential store, OAuth, pins and account binding; API exports remain explicit |
| `codex`, `grok`, `claude` | Independent native subscription admission/authentication; evaluator and API re-export selection remain explicit |
| `mcp` | MCP client integration |
| `web-fetch` | Local page fetching |
| `full` | All of these features, including Python and subscription dependencies |

The always-on `application::run_once_until_signal` takes your cancellation
future. It does not install Ctrl-C handling, open browsers or read terminal
secrets; those are plakd product adapters.

## Your manifest

This complete manifest supports copying a scripted example and
`examples/common/scripted.rs` into a consumer crate:

```toml
[package]
name = "my-agent"
version = "0.1.0"
edition = "2024"
rust-version = "1.100.0"

[dependencies]
plakous = { version = "0.0.5", features = ["composition", "sessions-sqlite"] }
tokio = { version = "1.48", features = ["rt-multi-thread", "macros", "sync", "time"] }
serde_json = "1.0"
uuid = { version = "1.18", features = ["v4"] }
futures-util = "0.3"
tempfile = "3.23"
```

To build from a matching source checkout, replace `version = "0.0.5"` with
`path = "../plak/crates/plakous"` and keep the same features.

Select `openrouter` as well for `provider_direct`. These utility dependencies
belong to the examples, not the facade's API. Keep a downstream `Cargo.lock`,
fetch its closure, then use `--locked --offline` for reproducible offline runs.
The manifest plus lockfile in `tests/fixtures/js-embedder-consumer` additionally
pins the JavaScript-only API's external nameability; it is a compile fixture,
not a second runnable agent implementation.

No facade feature selection needs a `[patch]` table, including those that reach
the Python evaluator. The evaluators are linked into your program in process;
there is no evaluator executable to build, ship or locate.

## Examples

The repository examples use only the public facade plus the utility crates
above. Their shared scripted model is a deterministic Custom adapter, not a
repository test-support dependency. Run from the checkout root:

```sh
cargo run --locked -p plakous --example cancellation_shutdown
cargo run --locked -p plakous --example direct_custom_tool --features sessions-sqlite
cargo run --locked -p plakous --example durable_session --features sessions-sqlite
cargo run --locked -p plakous --example provider_direct --features openrouter \
  -- ./openrouter-key openai/gpt-4o-mini
cargo run --locked -p plakous --example mcp_tools --features mcp \
  -- TOOL /path/to/mcp-server [server-args...]
```

`provider_direct` uses a caller-supplied key-file path and one exact model
literal. With no arguments it prints what it needs and dispatches nothing. Its
live path is opt-in, not an offline test. Other embedders must not use
`with_plak_attribution`: those headers identify plakd product traffic.

`mcp_tools` starts an explicit stdio server, freezes one named tool and
registers its pack without calling the tool or a model. Use the frozen
registry's definitions when configuring the model, as in `direct_custom_tool`.
For a portable runtime, see the [wasm Worker example](../../examples/wasm-worker/README.md)
for OpenAI over a host-supplied HTTP port with a memory session store.

## Pick a presentation

Compile the desired presentation, convert its typed descriptor into
`plakous::tools::CellDescriptor`, and select it with the single profile constructor:

```rust,ignore
let descriptor: plakous::tools::CellDescriptor = compiled.into();
let profile = plakous::agent::LocalCompositionProfile::cell(&descriptor)?;
```

The descriptor selects the exact engine contract; supply the matching
in-process JavaScript or Python engine artifact. Product JavaScript and Python require
`ProductExtensionEvidence::cell` and the coding presentation kind. Native
Codex profiles forbid product extension evidence. Python has no separate
component identities: its receipt binds the complete descriptor and its exact
outer/nested projections, just as JavaScript does.

Use Direct for the smallest Custom-tool integration. Put your frozen registry's
selected definitions into `ProviderBehaviorConfiguration.tools` as local
`ConfiguredTool` entries; registering an executor alone does not expose it.
`direct_custom_tool` shows this, together with streamed turn events and a
reopen from a persisted locator string.

For enrolled Codex/OpenAI Code Mode, `CodexMinimalLocalCodeModeV1` exposes
`exec`/`wait` over a minimal nested coding catalog. Use
`CodexNativeLocalCodeModeV1` only when you need the exact seven-tool reference.
Custom models instead select `ProductJavaScriptCompositionV1` (`exec_js` and
`wait_js`), compile the Pi nested vocabulary, and attach independent
`ProductExtensionEvidence` with caller issuer and qualification-candidate
identities. Such a receipt is self-attestation, not successful live qualification.
`PythonPtcV1` is the explicit Python alternative on the micro-monty engine,
using the `composition-python` feature. Attach at most one profile/engine; there is no
language switching or fallback.

Select the profile from its compiled descriptor, then take the engine artifact
from `LocalCompositionEngineArtifact::javascript_v1()` or `python_v1()`; neither
takes a path. For either product-owned profile, derive the receipt with
`ProductExtensionEvidence::cell(&profile, &artifact, issuer, qualification,
&configuration)`; its limits come from the profile. Close the binding with
`LocalCompositionAttachment::builder(profile)`, supplying the artifact,
product evidence and coding presentation kind, and pass it to
`attach_local_composition(builder, Some(attachment))`. Native Codex profiles
use that same builder and attach path but forbid product evidence.

The attached session runs its cells on one evaluator thread inside your
process. The engines bound memory, fuel and recursion and capture stdout and
stderr, but they give no OS isolation from your process: use a container or
VM for that boundary. A session recorded by an earlier out-of-process
evaluator worker is refused on reopen as an incompatible session ("recorded …
evaluator engine contract changed; no inference was dispatched"); it is not
migrated.

Hosts that drive cells themselves can use `plakous::codemode` directly (the
`codemode` feature). A cell waiting on `call_tool(name, args)` can be
suspended to bytes as a `SuspendedCell`, dropped, and later restored and
resumed with the tool results, for example in a Durable Object across
hibernation. Python suspends on a single synchronous call and on
`await`/`asyncio.gather` batches.

## Typed Python SDK

The SDK is an explicit embedding choice through `composition-python`. It uses the
same in-process micro-monty engine, but exposes only `run_py` and starts each cell
with fresh globals. plakd selects it with `--composition py-sdk` or the root
settings picker, on a Direct-capable single-agent route.

Register the coding packs and SDK extensions with the same process service:

```rust,ignore
use std::sync::Arc;
use plakous::tools::{
    InMemoryPlanState, ProcessSessionTools, PythonHarnessSdkV1,
    ToolRegistryBuilder, register_packs, standard_coding_packs,
};

let process = Arc::new(ProcessSessionTools::posix_sh()?);
let mut registry = ToolRegistryBuilder::default();
register_packs(
    &standard_coding_packs(Arc::new(InMemoryPlanState::new()), process.clone()),
    &mut registry,
)?;
PythonHarnessSdkV1::register_into(&mut registry, process)?;
let registry = registry.freeze();
let sdk = PythonHarnessSdkV1::compile(job_config, registry.clone(), target)?;
let profile = LocalCompositionProfile::cell(&(&sdk).into())?;
let artifact = LocalCompositionEngineArtifact::python_v1()?;
let receipt = ProductExtensionEvidence::cell(
    &profile, &artifact, issuer, qualification, &configuration,
)?;
let attachment = LocalCompositionAttachment::builder(profile)
    .engine_artifact(artifact)
    .product_extension_evidence(receipt)
    .build()?;
let builder = attach_local_composition(builder, Some(attachment))?;
```

Here `target` is the exact projection identity for your compiled provider
configuration; expose the `run_py` marker as a local ordinary function. Attach
the matching SDK outer projection, not a Direct coding menu. The SDK needs no
coding-presentation kind. Mutations require an explicitly permitting tool
policy and a required-durability backend, such as `SessionBackend::sqlite`.

SDK code awaits `ctx.read/list/grep`, `fs.apply([fs.Write(...), ...])`,
`proc.run/shell/start/poll/stdin/cancel/join`, `plan.update` and
`state.get/put/list/drop`. For example:

```python
files = await asyncio.gather(ctx.read("a.txt"), ctx.read("b.txt"))
await fs.apply([fs.Write("combined.txt", files[0].text + files[1].text,
                        expect="absent")])
await state.put("last_files", [file.path for file in files])
print(await state.get("last_files"))
```

Use keyword arguments or one argument dictionary. `help(tool)` prints the
typed signature; there is no pre-run type checker. Named state survives exact reopen and
publishes only with a successful presented terminal; globals do not survive.
Invalid state keys/values raise `ValueError`, capacity refusals raise
`OverflowError`, and nested tool failures raise `ToolError`. Values are bounded
by their encoded representation (1 MiB per result, 16 MiB per cell); the
foreground budget is 300 seconds. There is no wait tool: use `proc.start` for
long jobs. Processes have the user's full authority and are not sandboxed.
plakd restricts its `py-sdk` selection to a single-agent root: product child
tiers and optional tool namespaces cannot select it. The library has no tree
or root/child distinction; an embedder can attach the SDK to any isolated
single agent with the required fixed catalog and authority. Output over
16 KiB carries a `Ref` that `ctx.read` can page when available;
references evict oldest-first. Export v14 carries the committed named values;
v13 imports retain them and v12 and older are refused. Oversized puts are refused before storing a value
that could not be read back within the per-result quota.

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
sealed authority and pass both to `OpenAiPlatformModel::new` on native builds
or `with_http_transport` on wasm. Call `configured().await` on the resulting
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
sealed; `provider_model_projection_identity` derives a projection target; and
`compile_local_composition_plan` compiles the no-Direct-exposure harness plan
for an attached evaluator. You still supply your own issuer identities, policy
and evidence. Conflicting inputs are refused, not repaired.

## Durability and lifecycle

Mutating tools need `LocalDurabilityDisposition::DurableRequired` **and** a
session store. Select `store` (alias `sessions-sqlite`) and construct a file
backend through `AgentSessions`.
Store and workspace paths must not pass through a symlink; the store refuses
them as storage unavailable. On macOS, `/tmp` and `/var` (and so the default
temporary directory) are symlinks: canonicalize such a path first, as the
examples do with `std::fs::canonicalize`.
SQLite stores are format-epoch bound: old schemas/checkpoints are not migrated
or decoded. The session export document is the cross-build carrier, supporting
its current and immediately previous document version; a `SessionLocator` is
not a cross-build export.

Within the same format/build, persist a locator with `to_string()` after
release and recover it with `parse::<SessionLocator>()` on restart. Keep the
backend and immutable runtime binding consistent. `SessionOperationId` is an
idempotency key: reuse it for an identical logical operation's retry, never for
different inputs.
Compaction operation IDs must not end in `:placeholders`: that suffix is
reserved for the runtime's unpaid continuation of a failed fold. External
compaction submissions with it return a typed invalid-input refusal before
writing the ledger.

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
