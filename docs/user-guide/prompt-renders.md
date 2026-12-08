# Prompt renders

The prompt modules render what a model sees and pin each model-visible string
with a sha256 in code: the facade's `crates/plakous/src/prompt_impl` (family
bases, identity, PTC harness, skills and content filter) and the hosted child
prompts in `crates/hosting/plakd-core/src/hosted/child_prompts.rs`. The tests
render in memory and write no artifacts; a fresh clone passes with nothing
generated.

## Run the render tests

```text
just prompts render
```

This runs the `prompt_impl::` unit tests of `plakous` and the
`hosted::child_prompts::` unit tests of `plakd-core` through `just nextest`,
one package at a time with `--no-tests=fail`, so a filter that matches no test
fails instead of passing empty.

## Update the pins

A prompt change makes its pin test fail, naming each drifted pin id with its
new digest. That failure is the point: model-visible text changes
deliberately. Review the change, copy the reported digest into the pin table
beside the text, and rerun:

```text
just prompts pins
```

## Where to change what the model sees

| What the model sees | Where to change it |
| --- | --- |
| Family Direct base | `crates/plakous/src/prompt_impl/bases/{claude,grok,codex}.rs` |
| Pi base (OpenRouter Direct) | `crates/plakous/src/prompt_impl/bases/pi.rs` |
| JS/Python PTC harness | `crates/plakous/src/prompt_impl/ptc.rs` |
| Workspace / `You are {model}` / VCS / working agreements | `crates/plakous/src/prompt_impl/identity.rs` |
| Spawn, mail, wait, submit, merge, discard | `crates/hosting/plakd-core/src/orchestration/tree/text/mod.rs`, with the argument descriptions in `crates/hosting/plakd-core/src/orchestration/tools/registrations.rs` |
| Child Start / reminder / force | `crates/hosting/plakd-core/src/hosted/child_prompts.rs` |
| Coding tool descriptions | the file and process packs’ `crates/plakous/src/packs/{files,process}/text.rs` and `crates/plakous/src/composition/text.rs`; Claude Bash in `crates/plakous/src/packs/process/projection.rs`; pi `read`/`edit`/`write` in `crates/plakous/src/packs/files/mod.rs` and pi `bash`/`wait`/`stop` in `crates/plakous/src/packs/process/text.rs` (schemas in `pi.rs`) |

## Native CLI captures

```text
just prompts native-compare
```

Captures all four installed clients into the gitignored local capture directory. Pass vendor
names to select a subset, or `--output` to choose another local artifact directory:

```text
just prompts native-compare claude
just prompts native-compare codex grok
```

Each vendor directory contains `hello.md`, the strict `hello.request.json`,
redacted `hello.headers.json`, and `pin.json` identifying the installed binary
version and capture conditions. These are **private local request artifacts**, not shareable fixtures: even
with secret and identifier redaction, they contain full prompt and tool content,
local paths and host metadata. Never commit or attach them; manually review
only safe structural facts extracted from them before publication.

The clients use isolated configuration, synthetic credentials and local mock
responses. Your existing login is not used. Claude runs through the interactive
CLI with a synthetic OAuth token; `claude-1` is the account reference, not a
claim that the real account was exercised. The print/SDK entrypoint is not
substituted for the interactive request. An explicitly supplied `--from` file
must actually contain a CLI request body; ordinary debug logs may not contain
one.

These artifacts let you inspect request shapes and prompts. They do not prove
live authentication, successful provider execution or retry behavior, and
native capture is not part of the gate. Generated files are never committed.
